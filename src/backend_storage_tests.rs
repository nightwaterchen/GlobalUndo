//! All file conflicts below are confined to a new demo directory. No hooks or real user vault.
use super::*;
use crate::core::vault::{KdfParams, PasswordVault};
use std::fs;

fn fixture(vault_enabled: bool) -> (Backend, PathBuf) {
    let dir = std::env::temp_dir().join(format!("globalundo-write-{}", core::id()));
    let backend = Backend::start(dir.clone(), true, None).unwrap();
    backend.clear_demo();
    if vault_enabled {
        let vault = PasswordVault::create(
            &dir,
            "fixture",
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
        let mut s = backend.state.lock().unwrap();
        s.vault = Some(vault);
        s.vault_configured = true;
        s.replace_engine(Engine::new(Store::in_memory(Default::default())));
    }
    (backend, dir)
}

#[test]
fn image_only_storage_error_does_not_block_verified_text() {
    let (backend, dir) = fixture(false);
    {
        let mut state = backend.state.lock().unwrap();
        state.error = true;
        state.status = "保存失败 · 正在重试，退出将丢失未保存图片".into();
        state.pending_images.push(PendingImageWrite {
            formats: None,
            id: "pending-image".into(),
            meta: core::ImageMeta {
                sha256: "a".repeat(64),
                width: 1,
                height: 1,
                ..Default::default()
            },
            desc: "pending".into(),
            kind: PendingImageKind::Clipboard {
                source_title: "fixture".into(),
            },
            payload: PendingImagePayload::Plain(Zeroizing::new(vec![1, 2, 3])),
            created_at: core::now(),
        });
    }
    assert!(can_accept_verified_text(&backend.state));
    drop(backend);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn unreadable_revocation_marker_blocks_startup_without_silently_dropping_it() {
    let (backend, dir) = fixture(false);
    backend.command(favorite("marker-baseline"));
    assert!(flush(&backend.state, &backend.signals));
    drop(backend);
    fs::write(dir.join("vault.revocations.json"), b"{not-json").unwrap();
    let result = Backend::start(dir.clone(), false, None);
    assert!(
        result.is_err(),
        "malformed revocation marker must stop startup"
    );
    assert_eq!(
        fs::read(dir.join("vault.revocations.json")).unwrap(),
        b"{not-json"
    );
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn missing_log_with_images_stops_before_startup_gc() {
    let (backend, dir) = fixture(false);
    let (sha, _) = audit_image();
    audit_copy(&backend);
    assert!(flush(&backend.state, &backend.signals));
    drop(backend);
    fs::rename(dir.join("records.dat"), dir.join("records.saved")).unwrap();
    let image = core::image_store::image_path(&dir, &sha).unwrap();
    assert!(image.is_file());
    assert!(recover_or_validate_storage(&dir).is_err());
    assert!(image.is_file());
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn repaired_log_marks_store_and_preserves_images_for_review() {
    let (backend, dir) = fixture(false);
    let (sha, _) = audit_image();
    audit_copy(&backend);
    assert!(flush(&backend.state, &backend.signals));
    drop(backend);
    let log = dir.join("records.dat");
    let bytes = fs::read(&log).unwrap();
    fs::write(&log, &bytes[..bytes.len() - 1]).unwrap();
    let store = Store::open(&log).unwrap();
    assert!(store.was_repaired());
    let image = core::image_store::image_path(&dir, &sha).unwrap();
    assert!(image.is_file());
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn cleanup_hash_mismatch_preserves_transition_and_old_copy() {
    let dir = std::env::temp_dir().join(format!("globalundo-transition-hash-{}", core::id()));
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("records.dat"), b"valid-new-log").unwrap();
    let staging = dir.join(".vault-disable-hash");
    fs::create_dir_all(&staging).unwrap();
    fs::write(staging.join("old-vault"), b"old-copy").unwrap();
    write_transition(
        &dir,
        &VaultTransition {
            op: "disable".into(),
            stage: "cleanup".into(),
            staging: ".vault-disable-hash".into(),
            committed_hashes: BTreeMap::from([(String::from("records.dat"), String::from("bad"))]),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(recover_or_validate_storage(&dir).is_err());
    assert!(dir.join("vault.transition").is_file());
    assert!(staging.is_dir());
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn empty_unmarked_staging_does_not_block_intact_log() {
    let (backend, dir) = fixture(false);
    backend.command(favorite("intact-before-empty-staging"));
    assert!(flush(&backend.state, &backend.signals));
    drop(backend);
    let staging = dir.join(".vault-setup-empty");
    fs::create_dir_all(&staging).unwrap();
    recover_or_validate_storage(&dir).unwrap();
    assert!(!staging.exists());
    let store = Store::open(dir.join("records.dat")).unwrap();
    assert!(store.chains.values().any(|chain| {
        chain
            .versions
            .iter()
            .any(|snapshot| snapshot.text.as_ref() == "intact-before-empty-staging")
    }));
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn locked_recapture_replaces_truncated_dek_image() {
    let (backend, dir) = fixture_clean_vault();
    let (sha, png) = audit_image();
    audit_copy(&backend);
    assert!(flush(&backend.state, &backend.signals));
    backend.command(Command::LockVault);
    let image = core::image_store::image_path(&dir, &sha).unwrap();
    let mut bytes = fs::read(&image).unwrap();
    bytes.truncate(20);
    fs::write(&image, bytes).unwrap();
    audit_copy(&backend);
    backend.command(Command::UnlockVault("fixture".into()));
    assert!(!backend.state.lock().unwrap().locked);
    assert_eq!(backend.load_image(&sha).unwrap(), png);
    drop(backend);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn pending_favorite_image_follows_category_rename() {
    let (backend, dir) = fixture(false);
    let (sha, png) = audit_image();
    let image = core::image_store::image_path(&dir, &sha).unwrap();
    fs::create_dir_all(&image).unwrap();
    backend.command(Command::SaveFavoriteImage {
        formats: None,
        meta: core::ImageMeta {
            sha256: sha,
            width: 1,
            height: 1,
            byte_size: png.len() as u32,
            format: "PNG".into(),
            source_path: String::new(),
        },
        png,
        desc: "pending-image".into(),
        category: "old-category".into(),
    });
    backend.command(Command::RenameFavoriteCategory {
        old_name: "old-category".into(),
        new_name: "new-category".into(),
    });
    fs::remove_dir(&image).unwrap();
    assert!(flush(&backend.state, &backend.signals));
    let store = Store::open(dir.join("records.dat")).unwrap();
    assert!(store
        .chains
        .values()
        .any(|chain| chain.pinned && chain.category == "new-category"));
    drop(backend);
    fs::remove_dir_all(dir).unwrap();
}

fn favorite(text: &str) -> Command {
    Command::SaveFavorite {
        formats: None,
        text: text.into(),
        app: "synthetic".into(),
        category: "提示词".into(),
    }
}

fn wait_for_retry(backend: &Backend) -> Duration {
    let start = Instant::now();
    while backend.state.lock().unwrap().error {
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "no automatic retry"
        );
        thread::sleep(Duration::from_millis(15));
    }
    start.elapsed()
}

fn assert_reopened(dir: &std::path::Path, expected: &[&str]) {
    let mut vault = PasswordVault::open_locked(dir, 0).unwrap();
    vault.unlock("fixture", 0).unwrap();
    let mut found = vault
        .chains
        .values()
        .flat_map(|c| c.versions.iter().map(|v| v.text.as_ref()))
        .collect::<Vec<_>>();
    found.sort();
    assert_eq!(found, expected);
}

#[test]
fn locked_mail_survives_failed_save_and_followup_without_plaintext_or_false_success() {
    let (backend, dir) = fixture(true);
    backend.command(Command::LockVault);
    assert!(matches!(
        backend.events.try_recv(),
        Ok(UiEvent::VaultFeedback {
            locked: true,
            done: true,
            ..
        })
    ));
    let blocked = dir.join("vault.dropbox");
    fs::create_dir(&blocked).unwrap();
    for name in ["first-synthetic", "second-synthetic"] {
        backend.command(favorite(name));
        let s = backend.state.lock().unwrap();
        assert!(
            s.error && s.locked && s.engine.store.chains.is_empty() && s.history.items.is_empty()
        );
        assert!(s.vault.as_ref().unwrap().is_locked());
        assert!(
            backend.events.try_recv().is_err(),
            "a failed save must not report success"
        );
    }
    backend.command(Command::UnlockVault("fixture".into()));
    assert!(backend.state.lock().unwrap().locked);
    assert!(matches!(
        backend.events.try_recv(),
        Ok(UiEvent::VaultFeedback {
            locked: true,
            done: false,
            ..
        })
    ));
    fs::remove_dir(&blocked).unwrap();
    backend.command(favorite("third-synthetic"));
    assert!(!backend.state.lock().unwrap().error);
    assert!(!String::from_utf8_lossy(&fs::read(&blocked).unwrap()).contains("-synthetic"));
    backend.command(Command::UnlockVault("fixture".into()));
    assert_eq!(backend.state.lock().unwrap().history.saved.len(), 3);
    assert_reopened(
        &dir,
        &["first-synthetic", "second-synthetic", "third-synthetic"],
    );
    drop(backend);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn failed_lock_wipes_keys_hides_history_and_retries_encrypted_snapshot_without_input() {
    let (mut backend, dir) = fixture(true);
    backend.attach_test_writer();
    backend.command(favorite("before"));
    let db = dir.join("vault.dat");
    let old = dir.join("prior.dat");
    fs::rename(&db, &old).unwrap();
    fs::create_dir(&db).unwrap();
    backend.command(favorite("pending"));
    assert!(backend.state.lock().unwrap().error);
    backend.command(Command::LockVault);
    {
        let s = backend.state.lock().unwrap();
        let vault = s.vault.as_ref().unwrap();
        assert!(s.locked && vault.is_locked() && backend.signals.vault_locked.load(Relaxed));
        assert!(
            s.error
                && s.history.items.is_empty()
                && s.engine.store.chains.is_empty()
                && vault.chains.is_empty()
        );
    }
    assert!(matches!(backend.events.try_recv(),
        Ok(UiEvent::VaultFeedback { locked: true, done: false, error, .. }) if !error.is_empty()));
    fs::remove_dir(&db).unwrap();
    fs::rename(&old, &db).unwrap();
    println!("锁定失败后自动补写 {:?}", wait_for_retry(&backend));
    assert!(backend
        .state
        .lock()
        .unwrap()
        .vault
        .as_ref()
        .unwrap()
        .is_locked());
    assert_reopened(&dir, &["before", "pending"]);
    drop(backend);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn writable_again_retries_both_store_types_without_new_input() {
    for vault in [false, true] {
        let (mut backend, dir) = fixture(vault);
        backend.attach_test_writer();
        let file = dir.join(if vault { "vault.dat" } else { "records.dat" });
        let old = dir.join("prior.dat");
        fs::rename(&file, &old).unwrap();
        fs::create_dir(&file).unwrap();
        backend.command(favorite("retry-fixture"));
        {
            let s = backend.state.lock().unwrap();
            assert!(s.error && s.engine.store.has_changes() && s.status.contains("保存失败"));
        }
        fs::remove_dir(&file).unwrap();
        fs::rename(&old, &file).unwrap();
        println!(
            "主密码={vault} 恢复后自动补写 {:?}",
            wait_for_retry(&backend)
        );
        if vault {
            assert_reopened(&dir, &["retry-fixture"]);
        } else {
            let store = Store::open(&file).unwrap();
            assert_eq!(store.chains.len(), 1);
            assert_eq!(
                store.chains.values().next().unwrap().versions[0]
                    .text
                    .as_ref(),
                "retry-fixture"
            );
        }
        drop(backend);
        fs::remove_dir_all(dir).unwrap();
    }
}

#[test]
fn normal_shutdown_flushes_pending_draft_before_its_timer() {
    let (mut backend, dir) = fixture(false);
    backend.attach_test_writer();
    let field = core::Field {
        key: "synthetic".into(),
        ..Default::default()
    };
    backend
        .state
        .lock()
        .unwrap()
        .engine
        .baseline(&field, "退出前的草稿", core::now());
    backend.state.save_tx.try_send(()).unwrap();
    backend.stop();
    let store = Store::open(dir.join("records.dat")).unwrap();
    assert_eq!(store.chains.len(), 1);
    assert_eq!(
        store.chains.values().next().unwrap().versions[0]
            .text
            .as_ref(),
        "退出前的草稿"
    );
    drop(backend);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn failed_setup_does_not_publish_a_vault_without_its_database() {
    let dir = std::env::temp_dir().join(format!("globalundo-setup-{}", core::id()));
    fs::create_dir_all(dir.join("vault.dat")).unwrap();
    let params = KdfParams {
        m_cost_kib: 64,
        t_cost: 1,
        p_cost: 1,
    };
    assert!(PasswordVault::create(&dir, "fixture", [], params, 0, 0).is_err());
    assert!(!PasswordVault::is_configured(&dir));
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn invalid_vault_or_mail_cannot_replace_verified_data_on_unlock() {
    for target in ["vault.dat", "vault.dropbox"] {
        let (backend, dir) = fixture(true);
        backend.command(favorite("saved"));
        backend.command(Command::LockVault);
        backend.command(favorite("pending"));
        let file = dir.join(target);
        let valid = fs::read(&file).unwrap();
        let mut broken = valid.clone();
        broken.pop();
        fs::write(&file, &broken).unwrap();
        backend.command(Command::UnlockVault("fixture".into()));
        {
            let s = backend.state.lock().unwrap();
            assert!(
                s.locked && s.vault.as_ref().unwrap().is_locked() && s.history.items.is_empty()
            );
        }
        assert_eq!(fs::read(&file).unwrap(), broken);
        fs::write(&file, valid).unwrap();
        backend.command(Command::UnlockVault("fixture".into()));
        assert_reopened(&dir, &["pending", "saved"]);
        drop(backend);
        fs::remove_dir_all(dir).unwrap();
    }
}

#[test]
fn system_lock_and_suspend_messages_only_match_session_lock_or_power_suspend() {
    use crate::platform::signals::is_system_lock_message;
    use windows::Win32::UI::WindowsAndMessaging::{
        PBT_APMRESUMEAUTOMATIC, PBT_APMRESUMESUSPEND, PBT_APMSUSPEND, WM_POWERBROADCAST,
        WM_WTSSESSION_CHANGE, WTS_CONSOLE_CONNECT, WTS_CONSOLE_DISCONNECT, WTS_REMOTE_CONNECT,
        WTS_REMOTE_DISCONNECT, WTS_SESSION_LOCK, WTS_SESSION_LOGOFF, WTS_SESSION_UNLOCK,
    };
    for code in [
        WTS_SESSION_LOCK,
        WTS_CONSOLE_DISCONNECT,
        WTS_REMOTE_DISCONNECT,
        WTS_SESSION_LOGOFF,
    ] {
        assert!(is_system_lock_message(WM_WTSSESSION_CHANGE, code as usize));
    }
    for code in [WTS_SESSION_UNLOCK, WTS_CONSOLE_CONNECT, WTS_REMOTE_CONNECT] {
        assert!(!is_system_lock_message(WM_WTSSESSION_CHANGE, code as usize));
    }
    assert!(is_system_lock_message(
        WM_POWERBROADCAST,
        PBT_APMSUSPEND as usize
    ));
    for code in [PBT_APMRESUMEAUTOMATIC, PBT_APMRESUMESUSPEND] {
        assert!(!is_system_lock_message(WM_POWERBROADCAST, code as usize));
    }
}

#[test]
fn clipboard_image_vault_lifecycle_rekey_locked_dropbox_and_load_roundtrip() {
    use crate::core::image_store::{has_image, image_path, DEK_MAGIC, DPAPI_MAGIC, DROP_MAGIC};

    let (backend, dir) = fixture(false);
    let png_a = b"\x89PNG\r\n\x1a\nsynthetic-clipboard-image-alpha-dpapi".to_vec();
    let png_b = b"\x89PNG\r\n\x1a\nsynthetic-clipboard-image-beta-locked".to_vec();
    let png_c = b"\x89PNG\r\n\x1a\nsynthetic-favorite-image-gamma-locked".to_vec();
    let sha_a = "1111aaaa2222bbbb3333cccc4444dddd5555eeee6666ffff7777000088889999";
    let sha_b = "2222bbbb3333cccc4444dddd5555eeee6666ffff77770000888899991111aaaa";
    let sha_c = "3333cccc4444dddd5555eeee6666ffff77770000888899991111aaaa2222bbbb";
    let sha_orphan = "9999000011112222333344445555666677778888aaaabbbbccccddddeeeeffff";

    // 1. Keyless clipboard image capture -> DPAPI (`GUIMG001`).
    record_clipboard_monitor_read(
        &backend.state,
        d::RichClipboardRead::Image {
            formats: None,
            png: png_a.clone(),
            sha256: sha_a.into(),
            width: 640,
            height: 480,
            format: "FILE".into(),
            source_path: r"C:\Screenshots\diagram.png".into(),
            source_title: "Explorer · Screenshots".into(),
            seq: 101,
        },
        Instant::now(),
        None,
    )
    .unwrap();
    backend.refresh_demo_history();

    let path_a = image_path(&dir, sha_a).unwrap();
    assert_eq!(&fs::read(&path_a).unwrap()[..8], DPAPI_MAGIC);
    assert_eq!(backend.load_image(sha_a).unwrap(), png_a);
    {
        let (_, hist) = backend.state.lock().unwrap().history();
        assert_eq!(hist.clipboards.len(), 1);
        assert_eq!(
            hist.clipboards[0].snapshot.text.as_ref(),
            "[图片 640×480 · diagram.png]"
        );
        assert_eq!(
            hist.clipboards[0]
                .snapshot
                .image
                .as_ref()
                .unwrap()
                .sha256
                .as_str(),
            sha_a
        );
    }

    // 2. SetupVault (keyless -> password vault): DPAPI -> DEK (`GUVIM001`) rekey.
    backend.command(Command::SetupVault {
        old_password: String::new(),
        new_password: "vault-img-pw".into(),
    });
    assert!(!dir.join("records.dat").exists());
    assert!(PasswordVault::is_configured(&dir));
    assert_eq!(&fs::read(&path_a).unwrap()[..8], DEK_MAGIC);
    assert_eq!(backend.load_image(sha_a).unwrap(), png_a);

    // 3. Lock vault -> `load_image` rejected, new clipboard & favorite images seal as `GUDIM001`.
    backend.command(Command::LockVault);
    assert!(backend.load_image(sha_a).is_err());

    record_clipboard_monitor_read(
        &backend.state,
        d::RichClipboardRead::Image {
            formats: None,
            png: png_b.clone(),
            sha256: sha_b.into(),
            width: 800,
            height: 600,
            format: "PNG".into(),
            source_path: String::new(),
            source_title: "msedge · 设计稿".into(),
            seq: 102,
        },
        Instant::now(),
        None,
    )
    .unwrap();
    backend.command(Command::SaveFavoriteImage {
        formats: None,
        meta: core::ImageMeta {
            sha256: sha_c.into(),
            width: 320,
            height: 240,
            byte_size: png_c.len() as u32,
            format: "PNG".into(),
            source_path: String::new(),
        },
        png: png_c.clone(),
        desc: "[图片 320×240 · 收藏图]".into(),
        category: "常用".into(),
    });

    let path_b = image_path(&dir, sha_b).unwrap();
    let path_c = image_path(&dir, sha_c).unwrap();
    assert_eq!(&fs::read(&path_b).unwrap()[..8], DROP_MAGIC);
    assert_eq!(&fs::read(&path_c).unwrap()[..8], DROP_MAGIC);
    assert!(backend.load_image(sha_b).is_err());
    {
        let s = backend.state.lock().unwrap();
        assert!(s.locked && s.engine.store.chains.is_empty() && s.history.items.is_empty());
    }

    // Plant an unreferenced orphan `.bin` to verify `UnlockVault` runs orphan GC after `prune`.
    fs::write(image_path(&dir, sha_orphan).unwrap(), b"orphan").unwrap();
    assert!(has_image(&dir, sha_orphan));

    // 4. UnlockVault -> `GUDIM001` automatically converts to `GUVIM001` and orphan is GC'd.
    backend.command(Command::UnlockVault("vault-img-pw".into()));
    assert!(!has_image(&dir, sha_orphan));
    assert_eq!(&fs::read(&path_a).unwrap()[..8], DEK_MAGIC);
    assert_eq!(&fs::read(&path_b).unwrap()[..8], DEK_MAGIC);
    assert_eq!(&fs::read(&path_c).unwrap()[..8], DEK_MAGIC);
    assert_eq!(backend.load_image(sha_a).unwrap(), png_a);
    assert_eq!(backend.load_image(sha_b).unwrap(), png_b);
    assert_eq!(backend.load_image(sha_c).unwrap(), png_c);
    {
        let (_, hist) = backend.state.lock().unwrap().history();
        assert_eq!(hist.clipboards.len(), 3);
        assert_eq!(hist.saved.len(), 1);
        assert_eq!(hist.saved[0].category.as_str(), "常用");
        assert!(hist
            .clipboards
            .iter()
            .any(|i| i.snapshot.text.as_ref() == "[图片 800×600 · PNG]"));
    }

    // 5. DisableVault -> DEK (`GUVIM001`) rekeys back to keyless DPAPI (`GUIMG001`) while keeping `images/`.
    backend.command(Command::DisableVault("vault-img-pw".into()));
    assert!(!PasswordVault::is_configured(&dir));
    assert!(dir.join("records.dat").is_file());
    assert_eq!(&fs::read(&path_a).unwrap()[..8], DPAPI_MAGIC);
    assert_eq!(&fs::read(&path_b).unwrap()[..8], DPAPI_MAGIC);
    assert_eq!(&fs::read(&path_c).unwrap()[..8], DPAPI_MAGIC);
    assert_eq!(backend.load_image(sha_a).unwrap(), png_a);
    assert_eq!(backend.load_image(sha_b).unwrap(), png_b);
    assert_eq!(backend.load_image(sha_c).unwrap(), png_c);

    let reopened = Store::open(dir.join("records.dat")).unwrap();
    assert_eq!(reopened.chains.len(), 3);

    drop(backend);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn use_item_reorders_ranked_and_clipboards_without_disturbing_saved_and_delete_chains_gcs_images() {
    use crate::core::image_store::has_image;

    let (backend, dir) = fixture(false);
    let png_fav = b"\x89PNG\r\n\x1a\nfav-sidecar-png-bytes".to_vec();
    let png_clip = b"\x89PNG\r\n\x1a\nclip-sidecar-png-bytes".to_vec();
    let sha_fav = "aaaa0000111122223333444455556666777788889999aaaabbbbccccddddeeee";
    let sha_clip = "bbbb0000111122223333444455556666777788889999aaaabbbbccccddddeeee";

    backend.command(Command::SaveFavoriteImage {
        formats: None,
        meta: core::ImageMeta {
            sha256: sha_fav.into(),
            width: 200,
            height: 100,
            byte_size: png_fav.len() as u32,
            format: "PNG".into(),
            source_path: String::new(),
        },
        png: png_fav.clone(),
        desc: "[图片 200×100 · 旧收藏图]".into(),
        category: "素材".into(),
    });
    thread::sleep(Duration::from_millis(5));
    backend.command(Command::SaveFavorite {
        formats: None,
        text: "较新的文字收藏".into(),
        app: "Code.exe".into(),
        category: "素材".into(),
    });
    thread::sleep(Duration::from_millis(5));
    record_clipboard_monitor_read(
        &backend.state,
        d::RichClipboardRead::Image {
            formats: None,
            png: png_clip.clone(),
            sha256: sha_clip.into(),
            width: 400,
            height: 300,
            format: "DIB".into(),
            source_path: String::new(),
            source_title: "mspaint".into(),
            seq: 201,
        },
        Instant::now(),
        None,
    )
    .unwrap();
    backend.refresh_demo_history();

    let (fav_img_cid, fav_txt_cid, clip_img_cid) = {
        let (_, hist) = backend.state.lock().unwrap().history();
        assert_eq!(hist.saved.len(), 2);
        assert_eq!(hist.saved[0].snapshot.text.as_ref(), "较新的文字收藏");
        assert_eq!(
            hist.saved[1].snapshot.text.as_ref(),
            "[图片 200×100 · 旧收藏图]"
        );
        assert_eq!(hist.clipboards.len(), 2);
        assert_eq!(
            hist.clipboards[0].snapshot.text.as_ref(),
            "[图片 400×300 · DIB]"
        );
        assert_eq!(
            hist.ranked[0].item.snapshot.text.as_ref(),
            "[图片 400×300 · DIB]"
        );
        (
            hist.saved[1].chain.to_string(),
            hist.saved[0].chain.to_string(),
            hist.clipboards[0].chain.to_string(),
        )
    };

    // 1. `UseItem` with `bump_order = true` moves `fav_img_cid` to top in `ranked`, `clipboards`, and `groups`,
    //    while keeping `saved` (`收藏` tab) order strictly `[fav_txt_cid, fav_img_cid]`.
    thread::sleep(Duration::from_millis(5));
    backend.command(Command::UseItem {
        chain_id: fav_img_cid.clone(),
        bump_order: true,
    });
    {
        let (_, hist) = backend.state.lock().unwrap().history();
        assert_eq!(hist.ranked[0].item.chain.as_str(), fav_img_cid);
        assert_eq!(hist.clipboards[0].chain.as_str(), fav_img_cid);
        assert_eq!(hist.groups[0].rows[0].chain.as_str(), fav_img_cid);
        assert_eq!(hist.saved[0].chain.as_str(), fav_txt_cid);
        assert_eq!(hist.saved[1].chain.as_str(), fav_img_cid);
        assert_eq!(hist.saved[1].use_count, 1);
    }

    // 2. Explicit `MoveToTop` with `in_favorites = true` also reorders inside `saved`.
    thread::sleep(Duration::from_millis(5));
    backend.command(Command::MoveToTop {
        chain_id: fav_img_cid.clone(),
        in_favorites: true,
    });
    {
        let (_, hist) = backend.state.lock().unwrap().history();
        assert_eq!(hist.saved[0].chain.as_str(), fav_img_cid);
        assert_eq!(hist.saved[1].chain.as_str(), fav_txt_cid);
    }

    // 3. `DeleteChains` deletes `clip_img_cid`, flushes to disk, and GCs its sidecar `.bin` while keeping `sha_fav`.
    assert!(has_image(&dir, sha_clip));
    assert!(has_image(&dir, sha_fav));
    backend.command(Command::DeleteChains {
        chain_ids: vec![clip_img_cid.clone()],
    });
    assert!(!has_image(&dir, sha_clip));
    assert!(has_image(&dir, sha_fav));
    {
        let (_, hist) = backend.state.lock().unwrap().history();
        assert!(!hist.items.iter().any(|i| i.chain.as_str() == clip_img_cid));
        assert_eq!(hist.clipboards.len(), 1);
    }
    let reopened = Store::open(dir.join("records.dat")).unwrap();
    assert!(!reopened.chains.contains_key(&clip_img_cid));
    assert!(reopened.chains.contains_key(&fav_img_cid));

    // 4. `Clear` with `keep_favorites = false` also GCs remaining favorite sidecar images.
    backend.clear_demo_filtered(true);
    assert!(has_image(&dir, sha_fav));
    backend.clear_demo_filtered(false);
    assert!(!has_image(&dir, sha_fav));

    drop(backend);
    fs::remove_dir_all(dir).unwrap();
}

fn audit_image() -> (String, Vec<u8>) {
    use crate::platform::clipboard_image::{encode_rgba_png, sha256_hex};
    let png = encode_rgba_png(1, 1, &[20, 66, 220, 255]).unwrap();
    (sha256_hex(&png), png)
}

fn audit_copy(b: &Backend) -> u32 {
    let (sha256, png) = audit_image();
    record_clipboard_monitor_read(
        &b.state,
        d::RichClipboardRead::Image {
            formats: None,
            png,
            sha256,
            width: 1,
            height: 1,
            format: "PNG".into(),
            source_path: String::new(),
            source_title: "fixture".into(),
            seq: 77,
        },
        Instant::now(),
        None,
    )
    .unwrap()
}

fn audit_guard(p: &std::path::Path) -> fs::File {
    use std::os::windows::fs::OpenOptionsExt;
    fs::OpenOptions::new()
        .read(true)
        .share_mode(3)
        .open(p)
        .unwrap()
}

#[test]
fn audit_corrupt_locked_img_does_not_block_text() {
    let (b, dir) = fixture(true);
    b.command(favorite("prior-synthetic"));
    b.command(Command::LockVault);
    audit_copy(&b);
    b.command(favorite("later-synthetic"));
    let (sha, _) = audit_image();
    let path = core::image_store::image_path(&dir, &sha).unwrap();
    let mut bytes = fs::read(&path).unwrap();
    *bytes.last_mut().unwrap() ^= 1;
    fs::write(&path, &bytes).unwrap();
    let original_corrupt = bytes.clone();
    for _ in 1..=2 {
        let mut v = PasswordVault::open_locked(&dir, 0).unwrap();
        v.unlock("fixture", 0)
            .expect("single corrupt locked image must not block text unlock");
        assert!(!v.is_locked());
        let all: Vec<_> = v
            .chains
            .values()
            .flat_map(|c| c.versions.iter().map(|e| e.text.as_ref()))
            .collect();
        assert!(all.contains(&"prior-synthetic") && all.contains(&"later-synthetic"));
        assert_eq!(
            fs::read(&path).unwrap(),
            original_corrupt,
            "corrupt image ciphertext must be preserved"
        );
    }
    drop(b);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn audit_image_retry_after_io_failure() {
    for mode in 0..3 {
        let (mut b, dir) = fixture(mode > 0);
        b.attach_test_writer();
        if mode == 2 {
            b.command(Command::LockVault);
        }
        let (sha, _) = audit_image();
        let path = core::image_store::image_path(&dir, &sha).unwrap();
        fs::create_dir_all(&path).unwrap();
        let _ = audit_copy(&b);
        assert!(
            b.state.lock().unwrap().error,
            "mode={mode}: initial image write failure must set error"
        );
        b.command(favorite("other"));
        assert!(
            b.state.lock().unwrap().error,
            "mode={mode}: subsequent text save must not clear pending image write error"
        );
        fs::remove_dir(&path).unwrap();
        let deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < deadline && b.state.lock().unwrap().error {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(
            !b.state.lock().unwrap().error && path.is_file(),
            "mode={mode}: image must auto-retry and succeed once writable"
        );
        let chains = if mode == 0 {
            Store::open(dir.join("records.dat")).unwrap().chains
        } else {
            let mut v = PasswordVault::open_locked(&dir, 0).unwrap();
            v.unlock("fixture", 0).unwrap();
            v.chains
        };
        let imgs = chains
            .values()
            .flat_map(|c| c.versions.iter())
            .filter(|v| v.image.as_ref().is_some_and(|im| im.sha256 == sha))
            .count();
        assert_eq!(
            imgs, 1,
            "mode={mode}: retried image ticket must persist exactly once"
        );
        drop(b);
        fs::remove_dir_all(dir).unwrap();
    }
}

#[test]
fn audit_setup_blocks_when_old_log_locked() {
    let (b, dir) = fixture(false);
    b.command(favorite("old-record"));
    let old = dir.join("records.dat");
    let guard = audit_guard(&old);
    b.command(Command::SetupVault {
        old_password: "".into(),
        new_password: "fixture".into(),
    });
    let ok = b
        .events
        .try_iter()
        .any(|e| matches!(e, UiEvent::VaultFeedback { done: true, .. }));
    drop(guard);
    assert!(
        !ok,
        "SetupVault must not report success while old records.dat cannot be disposed"
    );
    assert!(
        !b.state.lock().unwrap().vault_configured,
        "failed SetupVault must not leave app claiming vault_configured=true while old log remains"
    );
    b.command(Command::SetupVault {
        old_password: "".into(),
        new_password: "fixture".into(),
    });
    let ok2 = b
        .events
        .try_iter()
        .any(|e| matches!(e, UiEvent::VaultFeedback { done: true, .. }));
    assert!(
        ok2 && !old.exists(),
        "retry after releasing old log must succeed and remove old log"
    );
    b.command(Command::Clear {
        keep_favorites: false,
    });
    b.command(Command::DisableVault("fixture".into()));
    let store = Store::open(&old).unwrap();
    assert_eq!(
        store.chains.len(),
        0,
        "cleared records must never resurrect after disabling vault"
    );
    drop(b);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn audit_disable_blocks_when_key_locked() {
    let (b, dir) = fixture(true);
    b.command(favorite("before"));
    let guard = audit_guard(&dir.join("vault.key"));
    b.command(Command::DisableVault("fixture".into()));
    let ok = b
        .events
        .try_iter()
        .any(|e| matches!(e, UiEvent::VaultFeedback { done: true, .. }));
    drop(guard);
    assert!(
        !ok,
        "DisableVault must not report success while vault.key cannot be removed"
    );
    assert!(
        dir.join("vault.dat").exists(),
        "vault.dat must remain valid when vault.key cannot be removed"
    );
    let mut v = PasswordVault::open_locked(&dir, 0).unwrap();
    v.unlock("fixture", 0)
        .expect("vault must remain unlockable after failed DisableVault");
    assert_eq!(v.chains.len(), 1);
    drop(b);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn audit_delete_does_not_gc_before_commit() {
    let (b, dir) = fixture(true);
    audit_copy(&b);
    let id = b
        .state
        .lock()
        .unwrap()
        .engine
        .store
        .chains
        .keys()
        .next()
        .unwrap()
        .clone();
    let (sha, _) = audit_image();
    let path = core::image_store::image_path(&dir, &sha).unwrap();
    assert!(path.exists());
    let guard = audit_guard(&dir.join("vault.dat"));
    b.command(Command::DeleteChains {
        chain_ids: vec![id.clone()],
    });
    let error = b.state.lock().unwrap().error;
    drop(guard);
    assert!(
        error,
        "delete with locked vault.dat must report write error"
    );
    assert!(
        path.is_file(),
        "image file must NOT be garbage-collected when delete commit fails"
    );
    let mut v = PasswordVault::open_locked(&dir, 0).unwrap();
    v.unlock("fixture", 0).unwrap();
    assert!(v.chains.contains_key(&id));
    drop(b);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn audit_protection_transition_revokes_protected_packet() {
    for mode in 0..3 {
        let (b, dir) = fixture(mode == 2);
        if mode == 2 {
            b.command(Command::LockVault);
        }
        let mut fb = PacketFallback {
            window: 0x1234,
            pid: 77,
            started: 42,
            app: "mock".into(),
            ..Default::default()
        };
        fb.units.extend("SYNTHETIC-PACKET".encode_utf16());
        fb.sync_live(&b.state, 100);
        assert_eq!(b.state.lock().unwrap().engine.store.chains.len(), 1);
        if mode == 1 {
            fb.commit(&b.state, &b.signals);
        }
        if mode == 2 {
            assert!(flush(&b.state, &b.signals));
        }
        fb.purge_and_suppress(0x1234, &b.state);
        assert!(flush(&b.state, &b.signals));
        let chains = if mode < 2 {
            Store::open(dir.join("records.dat")).unwrap().chains
        } else {
            let mut v = PasswordVault::open_locked(&dir, 0).unwrap();
            v.unlock("fixture", 0).unwrap();
            v.chains
        };
        assert_eq!(
            chains.len(),
            0,
            "mode={mode}: late protection signal for same protected field must revoke committed/dropbox packet"
        );
        drop(b);
        fs::remove_dir_all(dir).unwrap();
    }
}

#[test]
fn audit_temporary_image_cleaned_on_lock_and_clear() {
    let (b, dir) = fixture(true);
    audit_copy(&b);
    let (sha, _) = audit_image();
    let path = crate::platform::clipboard_image::materialize_temp_png_for_drop(
        &b.load_image(&sha).unwrap(),
    )
    .unwrap();
    assert!(path.is_file());
    b.command(Command::LockVault);
    assert!(
        !path.exists(),
        "managed temporary PNG must be removed when vault locks"
    );
    b.command(Command::UnlockVault("fixture".into()));
    let path2 = crate::platform::clipboard_image::materialize_temp_png_for_drop(
        &b.load_image(&sha).unwrap(),
    )
    .unwrap();
    assert!(path2.is_file());
    b.command(Command::Clear {
        keep_favorites: false,
    });
    assert!(
        !path2.exists(),
        "managed temporary PNG must be removed when history is cleared"
    );
    drop(b);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
#[ignore = "real clipboard test; run via tools/verify-clipboard.ps1 in an isolated window station"]
fn isolated_clipboard_stale_path_serves_snapshot() {
    use crate::platform::clipboard_image::{copy_image, decode_image_file_to_png, encode_rgba_png};
    use windows::Win32::{
        Foundation::HWND,
        System::DataExchange::{CloseClipboard, GetClipboardData, OpenClipboard},
        UI::Shell::{DragQueryFileW, HDROP},
    };
    assert_eq!(
        std::env::var("GU_ISOLATED_WINSTA").as_deref(),
        Ok("yes"),
        "real clipboard test must run inside an isolated window station"
    );
    let dir = std::env::temp_dir().join(format!("audit-stale-{}", core::id()));
    fs::create_dir(&dir).unwrap();
    let path = dir.join("current.png");
    fs::write(&path, audit_image().1).unwrap();
    let original = decode_image_file_to_png(&path).unwrap().0;
    let later = encode_rgba_png(1, 1, &[230, 5, 133, 255]).unwrap();
    fs::write(&path, &later).unwrap();
    copy_image(&original, path.to_str()).unwrap();
    let drop_path = unsafe {
        OpenClipboard(None::<HWND>).unwrap();
        let h = HDROP(GetClipboardData(15).unwrap().0);
        let mut buf = [0u16; 1024];
        let len = DragQueryFileW(h, 0, Some(&mut buf)) as usize;
        CloseClipboard().unwrap();
        PathBuf::from(String::from_utf16_lossy(&buf[..len]))
    };
    let content = fs::read(&drop_path).unwrap();
    assert_eq!(
        content, original,
        "HDROP must deliver saved snapshot A, not replacement file B"
    );
    assert_ne!(content, later);
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn stage1_disable_blocks_for_key_db_and_dropbox_and_reopens_cleanly() {
    for target_file in ["vault.key", "vault.dat", "vault.dropbox"] {
        let (b, dir) = fixture(true);
        b.command(favorite("keep-before-lock"));
        if target_file == "vault.dropbox" {
            b.command(Command::LockVault);
            b.command(favorite("locked-mail-item"));
            // Keep vault.dropbox on disk by unlocking only after guard? No: DisableVault unlocks first!
            // To lock vault.dropbox during disable, plant a readable valid dropbox or hold guard while unlocked.
            b.command(Command::UnlockVault("fixture".into()));
            // Create a valid empty/marker vault.dropbox to simulate a locked file handle on dropbox.
            fs::write(dir.join("vault.dropbox"), b"").unwrap();
        }
        while b.events.try_recv().is_ok() {}
        let guard = audit_guard(&dir.join(target_file));
        b.command(Command::DisableVault("fixture".into()));
        let ok = b
            .events
            .try_iter()
            .any(|e| matches!(e, UiEvent::VaultFeedback { done: true, .. }));
        drop(guard);
        assert!(!ok, "DisableVault must fail while {target_file} is held");
        assert!(
            PasswordVault::is_configured(&dir),
            "{target_file}: vault.key must remain"
        );
        assert!(
            dir.join("vault.dat").is_file(),
            "{target_file}: vault.dat must remain"
        );
        let mut reopened = PasswordVault::open_locked(&dir, 0).unwrap();
        reopened.unlock("fixture", 0).unwrap();
        assert!(reopened.chains.values().any(|c| c
            .versions
            .iter()
            .any(|v| v.text.as_ref() == "keep-before-lock")));
        // Retry once after releasing handle must succeed once cleanly.
        b.command(Command::DisableVault("fixture".into()));
        let ok2 = b
            .events
            .try_iter()
            .any(|e| matches!(e, UiEvent::VaultFeedback { done: true, .. }));
        assert!(ok2 && !PasswordVault::is_configured(&dir));
        let plain = Store::open(dir.join("records.dat")).unwrap();
        assert!(plain.chains.values().any(|c| c
            .versions
            .iter()
            .any(|v| v.text.as_ref() == "keep-before-lock")));
        drop(b);
        fs::remove_dir_all(dir).unwrap();
    }
}

#[test]
fn stage1_half_finished_and_legacy_conflict_states_preserve_originals() {
    // 1. Dual store conflict (both vault.key and records.dat)
    let dir1 = std::env::temp_dir().join(format!("stage1-dual-{}", core::id()));
    fs::create_dir_all(&dir1).unwrap();
    let mut s = Store::open(dir1.join("records.dat")).unwrap();
    s.upsert(core::Chain {
        id: "plain".into(),
        ..Default::default()
    });
    s.flush().unwrap();
    let _v = PasswordVault::create(
        &dir1,
        "pw",
        [core::Chain {
            id: "vault".into(),
            ..Default::default()
        }],
        KdfParams {
            m_cost_kib: 64,
            t_cost: 1,
            p_cost: 1,
        },
        0,
        0,
    )
    .unwrap();
    let err = recover_or_validate_storage(&dir1).unwrap_err();
    assert!(err.contains("并存"), "unexpected error: {err}");
    assert!(
        dir1.join("records.dat").is_file()
            && dir1.join("vault.key").is_file()
            && dir1.join("vault.dat").is_file()
    );
    fs::remove_dir_all(dir1).unwrap();

    // 2. Missing vault.dat when vault.key exists
    let dir2 = std::env::temp_dir().join(format!("stage1-missing-db-{}", core::id()));
    fs::create_dir_all(&dir2).unwrap();
    let _v = PasswordVault::create(
        &dir2,
        "pw",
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
    fs::remove_file(dir2.join("vault.dat")).unwrap();
    let err2 = recover_or_validate_storage(&dir2).unwrap_err();
    assert!(err2.contains("vault.dat"), "unexpected error: {err2}");
    assert!(dir2.join("vault.key").is_file());
    fs::remove_dir_all(dir2).unwrap();

    // 3. Interrupted enable transition rolls back cleanly to original records.dat
    let dir3 = std::env::temp_dir().join(format!("stage1-recover-enable-{}", core::id()));
    fs::create_dir_all(&dir3).unwrap();
    let staging = dir3.join(".vault-setup-sim");
    fs::create_dir_all(&staging).unwrap();
    let mut s3 = Store::open(staging.join("old-records.dat")).unwrap();
    s3.upsert(core::Chain {
        id: "orig".into(),
        versions: vec![core::Snapshot {
            id: "s1".into(),
            text: "survives-crash".into(),
            ..Default::default()
        }],
        ..Default::default()
    });
    s3.flush().unwrap();
    drop(s3);
    fs::write(dir3.join("vault.dat"), b"partial").unwrap();
    fs::write(
        dir3.join("vault.transition"),
        r#"{"op":"enable","stage":"commit","staging":".vault-setup-sim"}"#,
    )
    .unwrap();
    recover_or_validate_storage(&dir3).unwrap();
    assert!(!dir3.join("vault.dat").exists() && !dir3.join("vault.transition").exists());
    let restored = Store::open(dir3.join("records.dat")).unwrap();
    assert_eq!(
        restored.chains["orig"].versions[0].text.as_ref(),
        "survives-crash"
    );
    fs::remove_dir_all(dir3).unwrap();
}

#[test]
fn stage1_clear_keep_favorites_and_all_roundtrip_across_vault_toggle() {
    let (b, dir) = fixture(false);
    b.command(favorite("fav-keep"));
    audit_copy(&b);
    let non_fav_id = b
        .state
        .lock()
        .unwrap()
        .engine
        .store
        .chains
        .values()
        .find(|c| !c.pinned)
        .unwrap()
        .id
        .clone();
    let fav_id = b
        .state
        .lock()
        .unwrap()
        .engine
        .store
        .chains
        .values()
        .find(|c| c.pinned)
        .unwrap()
        .id
        .clone();
    b.command(Command::UseItem {
        chain_id: fav_id.clone(),
        bump_order: false,
    });
    b.command(Command::SetupVault {
        old_password: "".into(),
        new_password: "pw1".into(),
    });
    assert!(b.state.lock().unwrap().vault_configured);

    // Clear keeping favorites -> disable -> reopen -> re-enable
    b.command(Command::Clear {
        keep_favorites: true,
    });
    b.command(Command::DisableVault("pw1".into()));
    let s1 = Store::open(dir.join("records.dat")).unwrap();
    assert_eq!(s1.chains.len(), 1);
    assert!(!s1.chains.contains_key(&non_fav_id));
    assert_eq!(s1.chains[&fav_id].use_count, 1);
    b.command(Command::SetupVault {
        old_password: "".into(),
        new_password: "pw2".into(),
    });

    // Clear all -> disable -> reopen -> must stay empty
    b.command(Command::Clear {
        keep_favorites: false,
    });
    b.command(Command::DisableVault("pw2".into()));
    let s2 = Store::open(dir.join("records.dat")).unwrap();
    assert!(s2.chains.is_empty());
    drop(b);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn stage1_corrupt_truncated_locked_busy_image_and_wrong_password_checks() {
    use crate::platform::clipboard_image::{encode_rgba_png, sha256_hex};
    let (b, dir) = fixture(true);
    b.command(favorite("text-before"));
    let png_good = encode_rgba_png(1, 1, &[10, 200, 30, 255]).unwrap();
    let sha_good = sha256_hex(&png_good);
    let png_trunc = encode_rgba_png(1, 1, &[200, 10, 30, 255]).unwrap();
    let sha_trunc = sha256_hex(&png_trunc);
    let png_busy = encode_rgba_png(1, 1, &[30, 10, 200, 255]).unwrap();
    let sha_busy = sha256_hex(&png_busy);

    b.command(Command::LockVault);
    for (sha, png, seq) in [
        (&sha_good, &png_good, 81u32),
        (&sha_trunc, &png_trunc, 82),
        (&sha_busy, &png_busy, 83),
    ] {
        record_clipboard_monitor_read(
            &b.state,
            d::RichClipboardRead::Image {
                formats: None,
                png: png.clone(),
                sha256: sha.clone(),
                width: 1,
                height: 1,
                format: "PNG".into(),
                source_path: String::new(),
                source_title: "f".into(),
                seq,
            },
            Instant::now(),
            None,
        )
        .unwrap();
    }
    b.command(favorite("text-after"));

    // Truncate one locked image, hold exclusive lock on another
    let p_trunc = core::image_store::image_path(&dir, &sha_trunc).unwrap();
    let mut trunc_bytes = fs::read(&p_trunc).unwrap();
    trunc_bytes.truncate(16);
    fs::write(&p_trunc, &trunc_bytes).unwrap();

    let p_busy = core::image_store::image_path(&dir, &sha_busy).unwrap();
    let busy_guard = {
        use std::os::windows::fs::OpenOptionsExt;
        fs::OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(0)
            .open(&p_busy)
            .unwrap()
    };

    // Wrong password must still fail strictly
    let mut wrong = PasswordVault::open_locked(&dir, 0).unwrap();
    assert!(wrong.unlock("wrong-password", 0).is_err());

    // Correct password unlocks text + good image despite truncated and busy images
    let mut v = PasswordVault::open_locked(&dir, 0).unwrap();
    v.unlock("fixture", 0).unwrap();
    assert_eq!(v.load_image(&sha_good).unwrap(), png_good);
    assert!(v.unreadable_images.contains_key(&sha_trunc));
    assert!(v.unreadable_images.contains_key(&sha_busy));
    assert_eq!(fs::read(&p_trunc).unwrap(), trunc_bytes);

    // Release busy handle -> retry loading busy image succeeds & upgrades
    drop(busy_guard);
    assert_eq!(v.load_image(&sha_busy).unwrap(), png_busy);
    drop(v);
    b.command(Command::UnlockVault("fixture".into()));
    assert!(!b.state.lock().unwrap().locked);
    assert_eq!(b.load_image(&sha_busy).unwrap(), png_busy);
    assert!(!b
        .state
        .lock()
        .unwrap()
        .vault
        .as_ref()
        .unwrap()
        .unreadable_images
        .contains_key(&sha_busy));

    // Corrupt main vault.dat must still fail strictly
    let mut db = fs::read(dir.join("vault.dat")).unwrap();
    *db.last_mut().unwrap() ^= 1;
    fs::write(dir.join("vault.dat"), &db).unwrap();
    let mut broken = PasswordVault::open_locked(&dir, 0).unwrap();
    assert!(broken.unlock("fixture", 0).is_err());

    drop(b);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn stage1_shared_image_delete_and_pending_image_cancel_on_clear() {
    let (mut b, dir) = fixture(false);
    b.attach_test_writer();
    let (sha, png) = audit_image();
    // Save same image as both clipboard and favorite
    audit_copy(&b);
    b.command(Command::SaveFavoriteImage {
        formats: None,
        meta: core::ImageMeta {
            sha256: sha.clone(),
            width: 1,
            height: 1,
            byte_size: png.len() as u32,
            format: "PNG".into(),
            source_path: String::new(),
        },
        png: png.clone(),
        desc: "shared-fav".into(),
        category: "提示词".into(),
    });
    let clip_id = b
        .state
        .lock()
        .unwrap()
        .engine
        .store
        .chains
        .values()
        .find(|c| !c.pinned)
        .unwrap()
        .id
        .clone();
    b.command(Command::DeleteChains {
        chain_ids: vec![clip_id],
    });
    assert!(
        core::image_store::has_image(&dir, &sha),
        "shared favorite image must stay"
    );

    // Failed pending image removed by Clear must NOT be recreated after directory becomes writable
    let png2 = crate::platform::clipboard_image::encode_rgba_png(1, 1, &[99, 88, 77, 255]).unwrap();
    let sha2 = crate::platform::clipboard_image::sha256_hex(&png2);
    let p2 = core::image_store::image_path(&dir, &sha2).unwrap();
    fs::create_dir_all(&p2).unwrap();
    record_clipboard_monitor_read(
        &b.state,
        d::RichClipboardRead::Image {
            formats: None,
            png: png2,
            sha256: sha2.clone(),
            width: 1,
            height: 1,
            format: "PNG".into(),
            source_path: String::new(),
            source_title: "cancel-test".into(),
            seq: 99,
        },
        Instant::now(),
        None,
    )
    .unwrap();
    assert!(b.state.lock().unwrap().error);
    b.command(Command::Clear {
        keep_favorites: true,
    });
    fs::remove_dir(&p2).unwrap();
    thread::sleep(Duration::from_millis(1200));
    assert!(
        !p2.is_file(),
        "cleared pending image must not be recreated by retry thread"
    );
    assert!(
        core::image_store::has_image(&dir, &sha),
        "kept favorite image must remain"
    );
    drop(b);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn stage2_same_window_plain_vs_password_packet_separation_and_locked_revocation() {
    for locked_mode in [false, true] {
        let (b, dir) = fixture(locked_mode);
        if locked_mode {
            b.command(Command::LockVault);
        }
        let mut fb = PacketFallback {
            window: 0x2222,
            focus_hwnd: 0xA001,
            focus_seq: 10,
            pid: 88,
            started: 99,
            app: "mock".into(),
            ..Default::default()
        };
        // 1. User types in plain control 0xA001 (focus_seq=10) and commits.
        fb.units.extend("PLAIN-CONTROL-TEXT".encode_utf16());
        fb.commit(&b.state, &b.signals);

        // 2. Focus moves within same window to password control 0xB002 (focus_seq=11).
        fb.focus_hwnd = 0xB002;
        fb.focus_seq = 11;
        fb.units.extend("SECRET-CONTROL-TEXT".encode_utf16());
        fb.commit(&b.state, &b.signals);

        // 3. Late password protection arrives for control 0xB002 (focus_seq=11).
        assert!(fb.purge_and_suppress_control(0x2222, 0xB002, 11, &b.state));
        assert!(flush(&b.state, &b.signals));
        if locked_mode {
            assert!(
                b.state.lock().unwrap().vault.as_ref().unwrap().is_locked(),
                "locked revocation must never re-acquire private key"
            );
        }

        // Reopen and verify: plain control text is preserved, password control text has zero hits!
        let texts: Vec<String> = if locked_mode {
            let mut v = PasswordVault::open_locked(&dir, 0).unwrap();
            v.unlock("fixture", 0).unwrap();
            v.chains
                .values()
                .flat_map(|c| c.versions.iter().map(|s| s.text.to_string()))
                .collect()
        } else {
            let s = Store::open(dir.join("records.dat")).unwrap();
            s.chains
                .values()
                .flat_map(|c| c.versions.iter().map(|s| s.text.to_string()))
                .collect()
        };
        assert!(
            texts.iter().any(|t| t == "PLAIN-CONTROL-TEXT"),
            "locked={locked_mode}: plain control input in same window must be preserved: {texts:?}"
        );
        assert!(
            !texts.iter().any(|t| t.contains("SECRET-CONTROL-TEXT")),
            "locked={locked_mode}: protected control text must have zero hits: {texts:?}"
        );
        drop(b);
        fs::remove_dir_all(dir).unwrap();
    }
}

fn fixture_clean_vault() -> (Backend, PathBuf) {
    let (b, dir) = fixture(false);
    b.command(Command::SetupVault {
        old_password: String::new(),
        new_password: "fixture".into(),
    });
    assert!(!dir.join("records.dat").exists());
    assert!(PasswordVault::is_configured(&dir));
    let _ = b.events.try_iter().count();
    (b, dir)
}

fn reopen_all_texts(dir: &Path, vault: bool) -> Vec<String> {
    if vault {
        let mut v = PasswordVault::open_locked(dir, 0).unwrap();
        v.unlock("fixture", 0).unwrap();
        v.chains
            .values()
            .flat_map(|c| c.versions.iter().map(|s| s.text.to_string()))
            .collect()
    } else {
        Store::open(dir.join("records.dat"))
            .unwrap()
            .chains
            .values()
            .flat_map(|c| c.versions.iter().map(|s| s.text.to_string()))
            .collect()
    }
}

#[test]
fn reaudit_01_transition_interrupt_unmarked_staging_and_rollback_held_recovery() {
    // (a) Unmarked `.vault-setup-*` pre-commit interrupt: records.dat moved to staging before marker written.
    {
        let (b, dir) = fixture(false);
        b.command(favorite("reaudit01-enable-original"));
        audit_copy(&b);
        assert!(flush(&b.state, &b.signals));
        let (sha, png) = audit_image();
        let img_path = core::image_store::image_path(&dir, &sha).unwrap();
        assert!(img_path.is_file());
        drop(b);

        let staging = dir.join(".vault-setup-unmarked");
        fs::create_dir_all(&staging).unwrap();
        copy_dir_bins(
            &core::image_store::images_dir(&dir),
            &staging.join("old-images"),
        )
        .unwrap();
        fs::rename(dir.join("records.dat"), staging.join("old-records.dat")).unwrap();

        recover_or_validate_storage(&dir)
            .expect("unmarked .vault-setup-* with unique verifiable backup must recover");
        assert!(!PasswordVault::is_configured(&dir));
        let texts = reopen_all_texts(&dir, false);
        assert!(
            texts.iter().any(|t| t == "reaudit01-enable-original"),
            "recovered plain store must retain original text: {texts:?}"
        );
        assert_eq!(core::image_store::load(&dir, &sha, None).unwrap(), png);
        fs::remove_dir_all(dir).unwrap();
    }

    // (b) Unmarked `.vault-disable-*` pre-commit interrupt: vault files moved to staging before marker written.
    {
        let (b, dir) = fixture_clean_vault();
        b.command(favorite("reaudit01-disable-original"));
        assert!(flush(&b.state, &b.signals));
        drop(b);

        let staging = dir.join(".vault-disable-unmarked");
        let old_vault = staging.join("old-vault");
        fs::create_dir_all(&old_vault).unwrap();
        for name in ["vault.key", "vault.dat", "vault.dropbox"] {
            let src = dir.join(name);
            if src.exists() {
                fs::rename(&src, old_vault.join(name)).unwrap();
            }
        }

        recover_or_validate_storage(&dir)
            .expect("unmarked .vault-disable-* with unique verifiable vault must recover");
        assert!(
            PasswordVault::is_configured(&dir),
            "recovered vault must stay configured"
        );
        let texts = reopen_all_texts(&dir, true);
        assert!(
            texts.iter().any(|t| t == "reaudit01-disable-original"),
            "recovered vault must retain original text: {texts:?}"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    // (c) Rollback with `old-records.dat` held open must fail, keep marker, then recover after release.
    {
        let (b, dir) = fixture(false);
        b.command(favorite("reaudit01-rollback-held"));
        assert!(flush(&b.state, &b.signals));
        drop(b);

        let staging = dir.join(".vault-setup-held");
        fs::create_dir_all(&staging).unwrap();
        let staged_rec = staging.join("old-records.dat");
        fs::rename(dir.join("records.dat"), &staged_rec).unwrap();
        write_transition(
            &dir,
            &VaultTransition {
                op: "enable".into(),
                stage: "commit".into(),
                staging: ".vault-setup-held".into(),
                ..Default::default()
            },
        )
        .unwrap();

        let guard = audit_guard(&staged_rec);
        let first = recover_or_validate_storage(&dir);
        assert!(
            first.is_err(),
            "blocked rollback must fail instead of returning Ok and opening empty store"
        );
        assert!(
            dir.join("vault.transition").exists(),
            "blocked rollback must preserve vault.transition marker"
        );
        assert!(
            staged_rec.is_file(),
            "blocked rollback must keep staged backup"
        );
        drop(guard);

        recover_or_validate_storage(&dir).expect("retry rollback after lock release must succeed");
        assert!(!dir.join("vault.transition").exists());
        let texts = reopen_all_texts(&dir, false);
        assert!(
            texts.iter().any(|t| t == "reaudit01-rollback-held"),
            "text must be restored after rollback retry: {texts:?}"
        );
        // Second reopen must remain clean.
        recover_or_validate_storage(&dir).expect("second reopen must succeed");
        fs::remove_dir_all(dir).unwrap();
    }

    // (d) Multiple unmarked staging dirs or conflicting new records must refuse to guess and preserve originals.
    {
        let (b, dir) = fixture(false);
        b.command(favorite("reaudit01-ambiguous"));
        assert!(flush(&b.state, &b.signals));
        drop(b);
        fs::create_dir_all(dir.join(".vault-setup-a")).unwrap();
        fs::create_dir_all(dir.join(".vault-setup-b")).unwrap();
        assert!(
            recover_or_validate_storage(&dir).is_err(),
            "multiple unmarked staging dirs must refuse to guess"
        );
        assert!(dir.join(".vault-setup-a").exists());
        assert!(dir.join(".vault-setup-b").exists());
        assert!(dir.join("records.dat").is_file());
        fs::remove_dir_all(dir).unwrap();
    }

    // (e) Prepare-stage interrupt BEFORE old files moved must NOT delete original files in place.
    {
        let (b, dir) = fixture(false);
        b.command(favorite("reaudit01-prepare-inplace"));
        assert!(flush(&b.state, &b.signals));
        drop(b);
        let staging = dir.join(".vault-setup-prep");
        fs::create_dir_all(&staging).unwrap();
        write_transition(
            &dir,
            &VaultTransition {
                op: "enable".into(),
                stage: "prepare".into(),
                staging: ".vault-setup-prep".into(),
                expect_old_records: true,
                ..Default::default()
            },
        )
        .unwrap();
        recover_or_validate_storage(&dir)
            .expect("prepare rollback must preserve in-place records.dat");
        assert!(!staging.exists());
        assert!(!dir.join("vault.transition").exists());
        let texts = reopen_all_texts(&dir, false);
        assert!(texts.iter().any(|t| t == "reaudit01-prepare-inplace"));
        fs::remove_dir_all(dir).unwrap();
    }

    // (f) Commit-stage interrupt AFTER new vault committed must only finish cleanup, never roll back new writes.
    {
        let (b, dir) = fixture_clean_vault();
        b.command(favorite("reaudit01-committed-new"));
        assert!(flush(&b.state, &b.signals));
        drop(b);
        let staging = dir.join(".vault-setup-committed");
        fs::create_dir_all(&staging).unwrap();
        fs::write(staging.join("old-records.dat"), b"stale").unwrap();
        write_transition(
            &dir,
            &VaultTransition {
                op: "enable".into(),
                stage: "commit".into(),
                staging: ".vault-setup-committed".into(),
                expect_old_records: true,
                ..Default::default()
            },
        )
        .unwrap();
        recover_or_validate_storage(&dir).expect("committed enable must finish cleanup only");
        assert!(!staging.exists());
        assert!(PasswordVault::is_configured(&dir));
        let texts = reopen_all_texts(&dir, true);
        assert!(texts.iter().any(|t| t == "reaudit01-committed-new"));
        fs::remove_dir_all(dir).unwrap();
    }
}

#[test]
fn reaudit_02_cleanup_held_preserves_marker_and_retries() {
    let (b, dir) = fixture(false);
    b.command(favorite("reaudit02-before-enable"));
    assert!(flush(&b.state, &b.signals));
    b.command(Command::SetupVault {
        old_password: String::new(),
        new_password: "fixture".into(),
    });
    assert!(PasswordVault::is_configured(&dir));
    b.command(favorite("reaudit02-after-enable"));
    assert!(flush(&b.state, &b.signals));
    drop(b);

    // Simulate cleanup stage where old-records.dat in staging is still held open.
    let staging = dir.join(".vault-setup-cleanup-held");
    fs::create_dir_all(&staging).unwrap();
    let old_rec = staging.join("old-records.dat");
    {
        let mut s = Store::open(&old_rec).unwrap();
        s.upsert(core::Chain {
            id: "old-plain-id".into(),
            app: "mock".into(),
            title: "old".into(),
            field: "old".into(),
            field_key: "old".into(),
            versions: vec![core::Snapshot {
                id: "s1".into(),
                text: "old-plain-copy".into(),
                ..Default::default()
            }],
            ..Default::default()
        });
        s.flush().unwrap();
    }
    write_transition(
        &dir,
        &VaultTransition {
            op: "enable".into(),
            stage: "cleanup".into(),
            staging: ".vault-setup-cleanup-held".into(),
            ..Default::default()
        },
    )
    .unwrap();

    let guard = audit_guard(&old_rec);
    let while_held = recover_or_validate_storage(&dir);
    assert!(
        while_held.is_err(),
        "held old-records.dat during cleanup must NOT report clean Ok"
    );
    assert!(
        dir.join("vault.transition").exists(),
        "vault.transition must remain when cleanup fails"
    );
    drop(guard);

    recover_or_validate_storage(&dir).expect("cleanup must complete after lock release");
    assert!(
        !old_rec.exists(),
        "old-records.dat must be deleted after cleanup"
    );
    assert!(
        !staging.exists(),
        "staging dir must be removed after cleanup"
    );
    assert!(!dir.join("vault.transition").exists());
    let texts = reopen_all_texts(&dir, true);
    assert!(texts.iter().any(|t| t == "reaudit02-before-enable"));
    assert!(texts.iter().any(|t| t == "reaudit02-after-enable"));
    fs::remove_dir_all(dir).unwrap();

    // Reverse direction (disable cleanup held): staging/old-vault/vault.key held open must preserve marker & refuse next transition.
    {
        let (b, dir) = fixture(false);
        b.command(favorite("reaudit02-disable-kept"));
        assert!(flush(&b.state, &b.signals));
        let staging = dir.join(".vault-disable-cleanup-held");
        let old_vault = staging.join("old-vault");
        fs::create_dir_all(&old_vault).unwrap();
        let old_key = old_vault.join("vault.key");
        fs::write(&old_key, b"old-key-copy").unwrap();
        write_transition(
            &dir,
            &VaultTransition {
                op: "disable".into(),
                stage: "cleanup".into(),
                staging: ".vault-disable-cleanup-held".into(),
                ..Default::default()
            },
        )
        .unwrap();
        let guard = audit_guard(&old_key);
        let _ = b.events.try_iter().count();
        b.command(Command::SetupVault {
            old_password: String::new(),
            new_password: "fixture".into(),
        });
        assert!(
            !b.events
                .try_iter()
                .any(|e| matches!(e, UiEvent::VaultFeedback { done: true, .. })),
            "next transition must not overwrite pending cleanup marker"
        );
        assert!(dir.join("vault.transition").exists());
        assert!(recover_or_validate_storage(&dir).is_err());
        drop(guard);
        assert!(
            flush(&b.state, &b.signals),
            "flush retry must finish disable cleanup"
        );
        assert!(!staging.exists());
        assert!(!dir.join("vault.transition").exists());
        drop(b);
        recover_or_validate_storage(&dir).unwrap();
        let texts = reopen_all_texts(&dir, false);
        assert!(texts.iter().any(|t| t == "reaudit02-disable-kept"));
        fs::remove_dir_all(dir).unwrap();
    }
}

#[test]
fn reaudit_03_protected_revocation_held_dropbox_and_cross_lock() {
    for mode in ["held_single", "held_pair", "mid_lock"] {
        let (b, dir) = fixture(true);
        let mut fb = PacketFallback {
            window: 0x2222,
            focus_hwnd: 0xA001,
            focus_seq: 10,
            pid: 88,
            started: 99,
            app: "mock".into(),
            ..Default::default()
        };
        if mode != "mid_lock" {
            b.command(Command::LockVault);
        }
        if mode == "held_pair" || mode == "mid_lock" {
            fb.units.extend("ordinary-keep-03".encode_utf16());
            fb.commit(&b.state, &b.signals);
            fb.focus_hwnd = 0xB002;
            fb.focus_seq = 11;
        }
        fb.units.extend("protected-drop-03".encode_utf16());
        fb.commit(&b.state, &b.signals);
        if mode == "mid_lock" {
            b.command(Command::LockVault);
        }

        let guard = if mode.starts_with("held") {
            Some(audit_guard(&dir.join("vault.dropbox")))
        } else {
            None
        };
        let _revoked = fb.purge_and_suppress_control(0x2222, fb.focus_hwnd, fb.focus_seq, &b.state);
        assert!(
            b.state.lock().unwrap().vault.as_ref().unwrap().is_locked(),
            "{mode}: locked revocation must never re-acquire private key"
        );
        if mode.starts_with("held") {
            assert!(
                b.state.lock().unwrap().error,
                "{mode}: failed dropbox revocation must set error flag"
            );
        }
        drop(guard);

        // Retry without new user input (flush / writer retry)
        assert!(
            flush(&b.state, &b.signals),
            "{mode}: retry flush must succeed after unlock"
        );
        drop(b);

        let texts = reopen_all_texts(&dir, true);
        assert!(
            !texts.iter().any(|t| t.contains("protected-drop-03")),
            "{mode}: protected input must have zero hits after reopen: {texts:?}"
        );
        if mode == "held_pair" || mode == "mid_lock" {
            assert!(
                texts.iter().any(|t| t == "ordinary-keep-03"),
                "{mode}: ordinary input must remain intact: {texts:?}"
            );
        }
        fs::remove_dir_all(dir).unwrap();
    }

    // Plain store rewrite failure: keep pending revocation, hide from visible_chains/history, retry after release.
    {
        let (b, dir) = fixture(false);
        let mut fb = PacketFallback {
            window: 0x2222,
            focus_hwnd: 0xA001,
            focus_seq: 10,
            pid: 88,
            started: 99,
            app: "mock".into(),
            ..Default::default()
        };
        fb.units.extend("plain-keep-03".encode_utf16());
        fb.commit(&b.state, &b.signals);
        fb.focus_hwnd = 0xB002;
        fb.focus_seq = 11;
        fb.units.extend("plain-secret-03".encode_utf16());
        fb.commit(&b.state, &b.signals);

        let guard = audit_guard(&dir.join("records.dat"));
        let _ = fb.purge_and_suppress_control(0x2222, 0xB002, 11, &b.state);
        assert!(
            b.state.lock().unwrap().error,
            "failed plain rewrite must set error"
        );
        let visible_texts: Vec<String> = b
            .state
            .lock()
            .unwrap()
            .visible_chains()
            .into_iter()
            .flat_map(|c| {
                c.versions
                    .iter()
                    .map(|v| v.text.to_string())
                    .collect::<Vec<_>>()
            })
            .collect();
        assert!(
            !visible_texts.iter().any(|t| t.contains("plain-secret-03")),
            "pending revocation must be hidden from display/export even while disk rewrite is blocked"
        );
        drop(guard);
        assert!(flush(&b.state, &b.signals));
        drop(b);
        let texts = reopen_all_texts(&dir, false);
        assert!(texts.iter().any(|t| t == "plain-keep-03"));
        assert!(!texts.iter().any(|t| t.contains("plain-secret-03")));
        fs::remove_dir_all(dir).unwrap();
    }
}

#[test]
fn reaudit_04_orphan_encrypted_image_on_disable_vault() {
    for mode in ["orphan", "held_orphan"] {
        let (b, dir) = fixture_clean_vault();
        b.command(favorite("reaudit04-keep-text"));
        audit_copy(&b);
        assert!(flush(&b.state, &b.signals));
        let (sha, _) = audit_image();
        let img_path = core::image_store::image_path(&dir, &sha).unwrap();
        assert!(img_path.is_file());

        let img_chain_id = b
            .state
            .lock()
            .unwrap()
            .engine
            .store
            .chains
            .iter()
            .find(|(_, c)| c.versions.iter().any(|v| v.image.is_some()))
            .unwrap()
            .0
            .clone();
        let mut guard = Some(audit_guard(&img_path));
        b.command(Command::DeleteChains {
            chain_ids: vec![img_chain_id],
        });
        assert!(b
            .state
            .lock()
            .unwrap()
            .engine
            .referenced_images()
            .is_empty());
        if mode == "orphan" {
            guard = None;
        }
        let _ = b.events.try_iter().count();
        b.command(Command::DisableVault("fixture".into()));
        let done = b
            .events
            .try_iter()
            .any(|e| matches!(e, UiEvent::VaultFeedback { done: true, .. }));
        drop(guard);
        drop(b);

        let validation = recover_or_validate_storage(&dir);
        assert!(
            validation.is_ok(),
            "{mode}: storage must NEVER be left unopenable after DisableVault (done={done}): {validation:?}"
        );
        if mode == "orphan" {
            assert!(
                done,
                "orphan: DisableVault should succeed after cleaning orphan encrypted image"
            );
            assert!(!PasswordVault::is_configured(&dir));
            assert!(recover_or_validate_storage(&dir).is_ok());
            let texts = reopen_all_texts(&dir, false);
            assert!(texts.iter().any(|t| t == "reaudit04-keep-text"));
        } else {
            assert!(
                !done,
                "held_orphan: DisableVault must abort when orphan encrypted image is held"
            );
            assert!(PasswordVault::is_configured(&dir));
            let texts = reopen_all_texts(&dir, true);
            assert!(texts.iter().any(|t| t == "reaudit04-keep-text"));
        }
        fs::remove_dir_all(dir).unwrap();
    }
}

#[test]
fn reaudit_05_shared_hwnd_focus_seq_isolation_and_late_event() {
    for locked_mode in [false, true] {
        let (b, dir) = fixture(locked_mode);
        if locked_mode {
            b.command(Command::LockVault);
        }
        let mut fb = PacketFallback {
            window: 0x2222,
            focus_hwnd: 0xA001,
            focus_seq: 10,
            pid: 88,
            started: 99,
            app: "mock".into(),
            ..Default::default()
        };
        // Plain field A (shared HWND 0xA001, seq 10)
        fb.units.extend("ordinary-shared-A".encode_utf16());
        fb.commit(&b.state, &b.signals);
        // Password field B (same shared HWND 0xA001, seq 11)
        fb.focus_seq = 11;
        fb.units.extend("protected-shared-B".encode_utf16());
        fb.commit(&b.state, &b.signals);
        // Move to plain field C (same shared HWND 0xA001, seq 12) before late event for B arrives
        fb.focus_seq = 12;
        fb.units.extend("ordinary-shared-C".encode_utf16());

        // Late protection for B (seq 11) must revoke ONLY B and must NOT wipe A or live C.
        assert!(fb.purge_and_suppress_control(0x2222, 0xA001, 11, &b.state));
        assert!(
            !fb.suppressed,
            "locked={locked_mode}: late event for seq 11 must not suppress live seq 12"
        );
        fb.commit(&b.state, &b.signals);
        assert!(flush(&b.state, &b.signals));
        drop(b);

        let texts = reopen_all_texts(&dir, locked_mode);
        assert!(
            texts.iter().any(|t| t == "ordinary-shared-A"),
            "locked={locked_mode}: shared HWND plain A must be preserved: {texts:?}"
        );
        assert!(
            texts.iter().any(|t| t == "ordinary-shared-C"),
            "locked={locked_mode}: shared HWND plain C must be preserved: {texts:?}"
        );
        assert!(
            !texts.iter().any(|t| t.contains("protected-shared-B")),
            "locked={locked_mode}: protected B must have zero hits: {texts:?}"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    // Dedicated native password HWND remembered even after unmasking (new focus_seq),
    // and insufficient identity (0, 0) must NOT wipe ordinary drafts.
    {
        let (b, dir) = fixture(false);
        let mut fb = PacketFallback {
            window: 0x3333,
            focus_hwnd: 0xD001,
            focus_seq: 20,
            pid: 99,
            started: 1234,
            app: "mock".into(),
            ..Default::default()
        };
        fb.units.extend("ordinary-keep-05".encode_utf16());
        fb.commit(&b.state, &b.signals);
        assert!(
            !fb.purge_and_suppress_control(0x3333, 0, 0, &b.state),
            "insufficient control identity must not wipe whole window"
        );
        fb.remember_protected_native(99, 1234, 0xE002);
        assert!(fb.is_control_protected(99, 1234, 0x3333, 0xE002, 21));
        assert!(fb.is_control_protected(99, 1234, 0x3333, 0xE002, 22));
        assert!(!fb.is_control_protected(99, 1234, 0x3333, 0xD001, 23));
        drop(b);
        let texts = reopen_all_texts(&dir, false);
        assert!(texts.iter().any(|t| t == "ordinary-keep-05"));
        fs::remove_dir_all(dir).unwrap();
    }
}

#[test]
fn reaudit_06_delete_clipboard_chain_keeps_shared_pending_favorite() {
    let (b, dir) = fixture(false);
    let (sha, png) = audit_image();
    audit_copy(&b);
    assert!(flush(&b.state, &b.signals));
    let clip_id = b
        .state
        .lock()
        .unwrap()
        .engine
        .store
        .chains
        .keys()
        .next()
        .unwrap()
        .clone();
    let img_path = core::image_store::image_path(&dir, &sha).unwrap();
    let guard = audit_guard(&img_path);
    b.command(Command::SaveFavoriteImage {
        formats: None,
        meta: core::ImageMeta {
            sha256: sha.clone(),
            width: 1,
            height: 1,
            byte_size: png.len() as u32,
            format: "PNG".into(),
            source_path: String::new(),
        },
        png: png.clone(),
        desc: "favorite-shared-06".into(),
        category: "work".into(),
    });
    assert_eq!(b.state.lock().unwrap().pending_images.len(), 1);
    b.command(Command::DeleteChains {
        chain_ids: vec![clip_id],
    });
    assert_eq!(
        b.state.lock().unwrap().pending_images.len(),
        1,
        "deleting clipboard chain must NOT cancel independent pending favorite with same image hash"
    );
    drop(guard);
    assert!(flush(&b.state, &b.signals));
    drop(b);

    let s = Store::open(dir.join("records.dat")).unwrap();
    let pinned: Vec<_> = s.chains.values().filter(|c| c.pinned).collect();
    assert_eq!(
        pinned.len(),
        1,
        "reopened store must have exactly 1 pinned favorite"
    );
    assert_eq!(pinned[0].category, "work");
    assert_eq!(core::image_store::load(&dir, &sha, None).unwrap(), png);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn reaudit_07_pending_image_failure_does_not_block_text_unlock() {
    let (b, dir) = fixture(true);
    b.command(favorite("reaudit07-known-text"));
    assert!(flush(&b.state, &b.signals));
    b.command(Command::LockVault);

    let (sha, png) = audit_image();
    let img_path = core::image_store::image_path(&dir, &sha).unwrap();
    fs::create_dir_all(&img_path).unwrap();
    audit_copy(&b);
    assert_eq!(b.state.lock().unwrap().pending_images.len(), 1);

    // Wrong password must still fail.
    b.command(Command::UnlockVault("wrong-pass".into()));
    assert!(b.state.lock().unwrap().locked);

    // Correct password must unlock healthy text even while new pending image is blocked!
    b.command(Command::UnlockVault("fixture".into()));
    assert!(
        !b.state.lock().unwrap().locked,
        "blocked pending image must NOT prevent unlocking healthy saved text"
    );
    assert!(
        b.state
            .lock()
            .unwrap()
            .engine
            .store
            .chains
            .values()
            .any(|c| c
                .versions
                .iter()
                .any(|v| v.text.as_ref() == "reaudit07-known-text")),
        "known text must be readable after unlock"
    );
    assert!(
        b.state.lock().unwrap().error,
        "pending image warning must remain active until written"
    );

    // Switching master password while pending image is blocked must still be refused.
    let _ = b.events.try_iter().count();
    b.command(Command::DisableVault("fixture".into()));
    assert!(
        !b.events
            .try_iter()
            .any(|e| matches!(e, UiEvent::VaultFeedback { done: true, .. })),
        "DisableVault must still block while pending image depends on old key"
    );

    // Re-locking while pending image is blocked must keep pending image sealed without exposing plaintext.
    b.command(Command::LockVault);
    assert!(b.state.lock().unwrap().locked);
    assert!(matches!(
        b.state.lock().unwrap().pending_images[0].payload,
        PendingImagePayload::SealedLocked(_)
    ));
    b.command(Command::UnlockVault("fixture".into()));
    assert!(!b.state.lock().unwrap().locked);

    // Unblock image path and flush -> image written once and readable on reopen.
    fs::remove_dir(&img_path).unwrap();
    assert!(flush(&b.state, &b.signals));
    assert!(b.state.lock().unwrap().pending_images.is_empty());
    drop(b);

    let mut v = PasswordVault::open_locked(&dir, 0).unwrap();
    v.unlock("fixture", 0).unwrap();
    assert_eq!(v.load_image(&sha).unwrap(), png);
    let img_chains = v
        .chains
        .values()
        .filter(|c| {
            c.versions
                .iter()
                .any(|s| s.image.as_ref().is_some_and(|i| i.sha256 == sha))
        })
        .count();
    assert_eq!(
        img_chains, 1,
        "recovered pending image must appear exactly once"
    );
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn reaudit_08_missing_referenced_image_aborts_vault_transition() {
    for disable in [false, true] {
        let (b, dir) = if disable {
            fixture_clean_vault()
        } else {
            fixture(false)
        };
        b.command(favorite("reaudit08-text"));
        audit_copy(&b);
        assert!(flush(&b.state, &b.signals));
        let (sha, png) = audit_image();
        let img_path = core::image_store::image_path(&dir, &sha).unwrap();
        let archived = dir.join("archived-original-img");
        fs::rename(&img_path, &archived).unwrap();

        let _ = b.events.try_iter().count();
        if disable {
            b.command(Command::DisableVault("fixture".into()));
        } else {
            b.command(Command::SetupVault {
                old_password: String::new(),
                new_password: "fixture".into(),
            });
        }
        let done = b
            .events
            .try_iter()
            .any(|e| matches!(e, UiEvent::VaultFeedback { done: true, .. }));
        assert!(
            !done,
            "disable={disable}: transition must abort when referenced image is missing"
        );
        assert_eq!(
            PasswordVault::is_configured(&dir),
            disable,
            "disable={disable}: original store mode must be preserved"
        );

        // Restore image and retry -> must succeed and preserve exact image bytes.
        fs::rename(&archived, &img_path).unwrap();
        let _ = b.events.try_iter().count();
        if disable {
            b.command(Command::DisableVault("fixture".into()));
        } else {
            b.command(Command::SetupVault {
                old_password: String::new(),
                new_password: "fixture".into(),
            });
        }
        let done_after = b
            .events
            .try_iter()
            .any(|e| matches!(e, UiEvent::VaultFeedback { done: true, .. }));
        assert!(
            done_after,
            "disable={disable}: transition must succeed after restoring missing image"
        );
        drop(b);
        recover_or_validate_storage(&dir).unwrap();
        if disable {
            assert_eq!(core::image_store::load(&dir, &sha, None).unwrap(), png);
        } else {
            let mut v = PasswordVault::open_locked(&dir, 0).unwrap();
            v.unlock("fixture", 0).unwrap();
            assert_eq!(v.load_image(&sha).unwrap(), png);
        }
        fs::remove_dir_all(dir).unwrap();
    }

    // Whole images/ directory missing & corrupt image file must also abort transition.
    {
        let (b, dir) = fixture(false);
        b.command(favorite("reaudit08-dir-missing"));
        audit_copy(&b);
        assert!(flush(&b.state, &b.signals));
        let (sha, _) = audit_image();
        let img_dir = core::image_store::images_dir(&dir);
        let backup_dir = dir.join("images-backup-test");
        fs::rename(&img_dir, &backup_dir).unwrap();
        let _ = b.events.try_iter().count();
        b.command(Command::SetupVault {
            old_password: String::new(),
            new_password: "fixture".into(),
        });
        assert!(!b
            .events
            .try_iter()
            .any(|e| matches!(e, UiEvent::VaultFeedback { done: true, .. })));
        assert!(!PasswordVault::is_configured(&dir));

        // Restore dir but corrupt the referenced image file -> must also abort.
        fs::rename(&backup_dir, &img_dir).unwrap();
        let p = core::image_store::image_path(&dir, &sha).unwrap();
        fs::write(&p, b"corrupt-hdr").unwrap();
        let _ = b.events.try_iter().count();
        b.command(Command::SetupVault {
            old_password: String::new(),
            new_password: "fixture".into(),
        });
        assert!(!b
            .events
            .try_iter()
            .any(|e| matches!(e, UiEvent::VaultFeedback { done: true, .. })));
        assert!(!PasswordVault::is_configured(&dir));
        drop(b);
        fs::remove_dir_all(dir).unwrap();
    }
}

#[test]
fn pending_rich_image_stays_sealed_across_lock_and_recovers_all_formats() {
    let formats = Arc::new(core::ClipFormats {
        html: b"<p>private-html</p>".to_vec(),
        rtf: br"{\rtf1 private-rtf}".to_vec(),
        files: vec![r"C:\private-file.txt".into()],
    });
    for (locked_on_copy, unlock_first) in
        [(false, false), (false, true), (true, false), (true, true)]
    {
        let (b, dir) = fixture(true);
        let (sha, png) = audit_image();
        let path = core::image_store::image_path(&dir, &sha).unwrap();
        fs::create_dir_all(&path).unwrap();
        if locked_on_copy {
            b.command(Command::LockVault);
        }
        record_clipboard_monitor_read(
            &b.state,
            d::RichClipboardRead::Image {
                formats: Some(formats.clone()),
                png: png.clone(),
                sha256: sha.clone(),
                width: 1,
                height: 1,
                format: "PNG".into(),
                source_path: r"C:\private-path.png".into(),
                source_title: "private-title".into(),
                seq: 77,
            },
            Instant::now(),
            None,
        )
        .unwrap();
        if !locked_on_copy {
            b.command(Command::LockVault);
        }
        {
            let s = b.state.lock().unwrap();
            assert!(s.locked);
            assert_eq!(s.pending_images.len(), 1);
            let pending = &s.pending_images[0];
            assert!(
                pending.formats.is_none()
                    && pending.desc.is_empty()
                    && pending.meta.source_path.is_empty()
            );
            assert!(
                matches!(&pending.kind, PendingImageKind::Clipboard{source_title} if source_title.is_empty())
            );
            let PendingImagePayload::SealedLocked(ct) = &pending.payload else {
                panic!("锁定后仍然是明文")
            };
            assert!(!ct.record.windows(8).any(|s| s == b"private-"));
        }
        if unlock_first {
            b.command(Command::UnlockVault("fixture".into()));
        }
        fs::remove_dir(&path).unwrap();
        assert!(flush(&b.state, &b.signals));
        if !unlock_first {
            b.command(Command::UnlockVault("fixture".into()));
        }
        assert!(flush(&b.state, &b.signals));
        assert_eq!(b.state.lock().unwrap().engine.store.chains.len(), 1);
        drop(b);
        let mut v = PasswordVault::open_locked(&dir, 0).unwrap();
        v.unlock("fixture", 0).unwrap();
        assert_eq!(v.load_image(&sha).unwrap(), png);
        assert_eq!(v.chains.len(), 1);
        let snap = &v.chains.values().next().unwrap().versions[0];
        assert_eq!(snap.formats.as_ref().unwrap(), &formats);
        assert_eq!(snap.title, "private-title");
        assert_eq!(
            snap.image.as_ref().unwrap().source_path,
            r"C:\private-path.png"
        );
        drop(v);
        fs::remove_dir_all(dir).unwrap();
    }
}
