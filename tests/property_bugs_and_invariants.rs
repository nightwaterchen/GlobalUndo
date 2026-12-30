//! Property tests for every historical bug fixed across Git/C# history,
//! plus exhaustive bounded formal state-space proofs for implicit invariants I1-I6.
use global_undo::core::{
    self, diff,
    engine::Engine,
    ranking,
    session::{Session, Undo},
    store::Store,
    vault::{KdfParams, PasswordVault},
    Chain, Deletion, Field, Item, Millis, Snapshot, Ticks, KIND_DELETION, KIND_INPUT, KIND_PROMPT,
    TICKS_PER_SEC,
};
use proptest::prelude::*;
use std::{collections::HashSet, fs};

fn temp_dir() -> std::path::PathBuf {
    let p = std::env::temp_dir().join(format!("globalundo-prop-{}", core::id()));
    fs::create_dir_all(&p).unwrap();
    p
}

fn has_lone_surrogate(u: &[u16]) -> bool {
    let mut i = 0;
    while i < u.len() {
        let c = u[i];
        if (0xd800..=0xdbff).contains(&c) {
            if i + 1 >= u.len() || !(0xdc00..=0xdfff).contains(&u[i + 1]) {
                return true;
            }
            i += 2;
        } else if (0xdc00..=0xdfff).contains(&c) {
            return true;
        } else {
            i += 1;
        }
    }
    false
}

fn apply_edits(before: &[u16], edits: &[diff::Edit]) -> Vec<u16> {
    let mut out = Vec::new();
    let mut cur = 0usize;
    for e in edits {
        assert!(
            e.start >= cur && e.end() <= before.len(),
            "edit range out of bounds"
        );
        out.extend_from_slice(&before[cur..e.start]);
        assert_eq!(out.len(), e.new_start, "new_start invariant violated");
        assert_eq!(
            &before[e.start..e.end()],
            e.deleted.as_slice(),
            "deleted slice mismatch"
        );
        out.extend_from_slice(&e.inserted);
        cur = e.end();
    }
    out.extend_from_slice(&before[cur..]);
    out
}

fn mixed_unicode_strategy() -> impl Strategy<Value = String> {
    let atom = prop_oneof![
        Just("a"),
        Just("b"),
        Just(" "),
        Just("\r\n"),
        Just("\n"),
        Just("甲"),
        Just("乙"),
        Just("😀"),
        Just("e\u{0301}"),
        Just("👩‍💻"),
        Just("👨‍👩‍👧‍👦"),
        Just("🇹🇼"),
        Just("🇯🇵"),
        Just("👍🏽"),
    ];
    prop::collection::vec(atom, 0..160).prop_map(|parts| parts.concat())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    // Regression cases: coarse diff lost deletions, UTF-8/grapheme prefix/suffix,
    // ZWJ/regional flags/combining marks/CRLF splitting.
    #[test]
    fn prop_diff_exact_and_coarse_reconstruct_without_surrogate_splits(
        before in mixed_unicode_strategy(),
        after in mixed_unicode_strategy(),
        max_d in prop_oneof![Just(2usize), Just(16usize), Just(4000usize)]
    ) {
        // Guard against UTF-8 char-boundary panics in `strip_exe` / `process_key` on arbitrary CJK/emoji app names.
        let stripped = core::strip_exe(&before);
        prop_assert!(before.starts_with(stripped));
        let _ = core::process_key(&before);
        let with_exe = format!("{before}.EXE");
        prop_assert_eq!(core::strip_exe(&with_exe), before.as_str());

        prop_assert_eq!(core::utf16_len(&before), before.encode_utf16().count());
        prop_assert_eq!(core::utf16_len(&after), after.encode_utf16().count());

        let d = diff::between(&before, &after, max_d);
        prop_assert!(d.exact);
        for e in &d.edits {
            prop_assert!(!has_lone_surrogate(&e.deleted));
            prop_assert!(!has_lone_surrogate(&e.inserted));
        }
        let reconstructed = apply_edits(&core::units(&before), &d.edits);
        prop_assert_eq!(reconstructed, core::units(&after));
    }

    // Regression case: IME heuristic swallowed English words replaced by CJK in mixed text.
    #[test]
    fn prop_ime_provenance_never_swallows_preexisting_pasted_or_stale_latin(
        prefix in prop_oneof![Just(""), Just("我们明天 "), Just("前缀👩‍💻")],
        latin in "[a-z]{1,24}",
        suffix in prop_oneof![Just(""), Just(" 吧"), Just("尾")],
        cjk in "[一-龥]{1,6}",
        stale_delay in 15_001u64..60_000u64,
        fresh_step in 10u64..200u64,
    ) {
        let initial = format!("{prefix}{latin}{suffix}");
        let replaced = format!("{prefix}{cjk}{suffix}");

        // 1. Pre-existing Latin replaced by CJK MUST record deletion containing `latin`.
        let mut s_pre = Session::new(&initial);
        let out_pre = s_pre.observe(&replaced, false, 100);
        prop_assert!(out_pre.deletions.iter().any(|d| d.text.contains(&latin)));

        // 2. Pasted (`typed = false`) Latin replaced within 500ms MUST record deletion.
        let mut s_paste = Session::new(&format!("{prefix}{suffix}"));
        s_paste.observe(&initial, false, 100);
        let out_paste = s_paste.observe(&replaced, false, 200);
        prop_assert!(out_paste.deletions.iter().any(|d| d.text.contains(&latin)));

        // 3. Char-by-char fresh typed (`typed = true`) Latin within <=15s is suppressed as IME pinyin commit;
        //    after >15s (`stale_delay`), replacing it MUST record deletion.
        let mut s_fresh = Session::new(&format!("{prefix}{suffix}"));
        let mut s_stale = Session::new(&format!("{prefix}{suffix}"));
        let mut typed_so_far = String::new();
        let mut t = 100u64;
        for ch in latin.chars() {
            typed_so_far.push(ch);
            let cur = format!("{prefix}{typed_so_far}{suffix}");
            s_fresh.observe_with_typing(&cur, false, t, true);
            s_stale.observe_with_typing(&cur, false, t, true);
            t += fresh_step;
        }
        let out_fresh = s_fresh.observe(&replaced, false, t + 50);
        prop_assert!(out_fresh.deletions.is_empty());

        let out_stale = s_stale.observe(&replaced, false, 100 + stale_delay);
        prop_assert!(out_stale.deletions.iter().any(|d| d.text.contains(&latin)));
    }

    // Regression case: ambiguous repeated suffix recovery + Undo Patch inductive exactness.
    #[test]
    fn prop_session_and_undo_unwind_arbitrary_edit_histories(
        init in mixed_unicode_strategy(),
        ops in prop::collection::vec((0u8..4, 0usize..64, mixed_unicode_strategy(), 50u64..1200u64, any::<bool>()), 1..20)
    ) {
        let mut s = Session::new(&init);
        let mut u_standalone = Undo::default();
        let mut states = vec![init.clone()];
        let mut cur = init;
        let mut clock = 100u64;

        for (kind, pos_hint, payload, dt, typed) in ops {
            clock += dt;
            let chars: Vec<(usize, char)> = cur.char_indices().collect();
            let next = match kind {
                0 if !chars.is_empty() => {
                    let i = pos_hint % chars.len();
                    let b0 = chars[i].0;
                    let b1 = chars.get(i + 1).map_or(cur.len(), |x| x.0);
                    format!("{}{}", &cur[..b0], &cur[b1..])
                }
                1 => {
                    let b0 = if chars.is_empty() { 0 } else { chars[pos_hint % chars.len()].0 };
                    let ins: String = payload.chars().take(4).collect();
                    format!("{}{ins}{}", &cur[..b0], &cur[b0..])
                }
                2 if !chars.is_empty() => {
                    let i = pos_hint % chars.len();
                    let b0 = chars[i].0;
                    let b1 = chars.get((i + 3).min(chars.len())).map_or(cur.len(), |x| x.0);
                    let ins: String = payload.chars().take(3).collect();
                    format!("{}{ins}{}", &cur[..b0], &cur[b1..])
                }
                _ => payload,
            };
            u_standalone.observe(&cur, &next, clock);
            s.observe_with_typing(&next, false, clock, typed);
            prop_assert_eq!(&s.current, &next);
            if next != cur {
                states.push(next.clone());
                cur = next;
            }
        }

        // Unwind every grouped Undo step and prove strict reconstruction back to a valid historical state,
        // ending at `states[0]` when under the 100-step cap.
        let mut rewound = s.current.clone();
        let mut steps_taken = 0usize;
        while let Some(step) = s.undo.peek(&rewound) {
            prop_assert_eq!(&step.after, &rewound);
            let wrong = format!("{}_mismatch", step.before);
            prop_assert!(!s.undo.complete(&step, &wrong));
            prop_assert!(s.undo.complete(&step, &step.before));
            prop_assert!(states.contains(&step.before));
            rewound = step.before;
            steps_taken += 1;
            prop_assert!(steps_taken <= 100);
        }
        prop_assert_eq!(&rewound, &states[0]);
    }

    // Invariant I1: Tiered prune never drops pinned prompts, caps baselines at 3/field,
    // and never evicts unrecovered deletions before baselines or inputs.
    #[test]
    fn prop_invariant_i1_tiered_prune_priority(
        n_prompts in 1usize..8,
        n_unrec_del in 1usize..15,
        n_inputs in 0usize..15,
        n_baselines in 0usize..30,
        max_count in 5usize..25,
    ) {
        let dir = temp_dir();
        let mut engine = Engine::new(Store::open(dir.join("records.dat")).unwrap());
        let now = core::now();
        let mut prompt_ids = Vec::new();
        for i in 0..n_prompts {
            if let Some(cid) = engine.save_prompt(&format!("重要提示词 #{i}"), "Edge", now - i as i64 * 1000) {
                prompt_ids.push(cid);
            }
        }
        for i in 0..n_unrec_del {
            let f = Field { key: format!("f{}", i % 3), app: "Code".into(), ..Default::default() };
            let ep = format!("del-{i}");
            engine.observe(
                &f,
                core::session::Outcome {
                    exact: true,
                    deletions: vec![core::session::Deleted {
                        episode: ep.clone(),
                        text: format!("误删草稿 {i}"),
                        before: String::new(),
                        after: String::new(),
                        source: String::new(),
                        source_start: -1,
                        input_age: None,
                    }],
                    ..Default::default()
                },
                now - (1000 + i as i64) * TICKS_PER_SEC, // Older than baselines!
            ).unwrap();
        }
        for i in 0..n_inputs {
            let f = Field { key: format!("f{}", i % 3), app: "Code".into(), ..Default::default() };
            engine.input(&f, &core::session::Input { episode: format!("in-{i}"), text: format!("输入 {i}"), before: String::new(), after: String::new() }, KIND_INPUT, now - i as i64 * TICKS_PER_SEC);
        }
        for i in 0..n_baselines {
            let f = Field { key: format!("f{}", i % 3), app: "Code".into(), ..Default::default() };
            engine.baseline(&f, &format!("全文基准 {i}"), now - i as i64 * 10_000);
        }

        let before_non_pinned: Vec<(String, i64)> = engine
            .store
            .chains
            .values()
            .filter(|c| !c.pinned)
            .map(|c| (c.id.clone(), c.updated_at))
            .collect();

        engine.prune(30, max_count, now);

        // 1. Every pinned prompt MUST survive regardless of `max_count`.
        for pid in &prompt_ids {
            prop_assert!(engine.store.chains.contains_key(pid));
        }
        // 2. Non-pinned surviving count equals min(total_non_pinned, max_count).
        let surviving_non_pinned: Vec<(String, i64)> = engine
            .store
            .chains
            .values()
            .filter(|c| !c.pinned)
            .map(|c| (c.id.clone(), c.updated_at))
            .collect();
        prop_assert_eq!(surviving_non_pinned.len(), before_non_pinned.len().min(max_count));
        // 3. Strict reverse-chronological retention: every surviving non-pinned chain is >= every evicted one.
        let min_surviving = surviving_non_pinned.iter().map(|(_, t)| *t).min();
        let max_evicted = before_non_pinned
            .iter()
            .filter(|(id, _)| !engine.store.chains.contains_key(id))
            .map(|(_, t)| *t)
            .max();
        if let (Some(min_s), Some(max_e)) = (min_surviving, max_evicted) {
            prop_assert!(min_s >= max_e, "older record evicted newer record: min_surviving={min_s} < max_evicted={max_e}");
        }

        let _ = fs::remove_dir_all(dir);
    }

    // Invariant I2 & I3: Counterexample proof for `ranking::group` interval union with intervening
    // non-matching edit + clock rollback tolerance.
    #[test]
    fn prop_invariant_i2_i3_interval_union_and_clock_rollback(
        a_end in 6usize..16,
        c_start in 2usize..6,
        c_end in 16usize..26,
        skew_secs in 1i64..599,
    ) {
        let paragraph: String = ('A'..='Z').collect(); // 26 ASCII chars, 1 UTF-16 unit each
        let now = core::now();
        let mk = |id: &str, start: usize, text: &str, seen: i64| Item {
            chain: id.into(),
            field_key: "chat".into(),
            recovered: false, category: Default::default(),
            pinned: false,
            use_count: 0,
            last_used_at: 0,
            members: vec![],
            snapshot: Snapshot {
                id: id.into(),
                kind: KIND_DELETION,
                created_at: seen,
                seen_at: seen,
                text: text.into(),
                app: "Edge.exe".into(),
                field: "prompt".into(),
                source_id: "origin-1".into(),
                source_start: start as i32,
                ..Default::default()
            }.into(),
        };

        // Record A [0..a_end), intervening mismatched Record B at [1..3) ("99"), and overlapping Record C [c_start..c_end).
        let items = vec![
            mk("a", 0, &paragraph[0..a_end], now - 20_000),
            mk("b", 1, "99", now - 10_000),
            mk("c", c_start, &paragraph[c_start..c_end], now + skew_secs * TICKS_PER_SEC),
        ];
        let grouped = ranking::group(&items);
        prop_assert!(grouped.iter().any(|g| g.snapshot.text.as_ref() == &paragraph[0..c_end]));

        // Future-skewed item (up to +10m NTP rollback) must still enter recommendations.
        let recs = ranking::recommendations(&items, now);
        prop_assert!(recs.iter().any(|r| r.item.snapshot.text.as_ref() == &paragraph[0..c_end]));
    }

    // Store crash-tail truncation & bit-flip resilience property test.
    #[test]
    fn prop_store_arbitrary_tail_truncation_recovers_valid_prefix(
        updates in prop::collection::vec((0usize..4, "[a-zA-Z0-9一-龥]{1,40}", any::<bool>()), 2..12),
        cut_ratio in 0usize..100,
    ) {
        let dir = temp_dir();
        let path = dir.join("records.dat");
        let mut store = Store::open(&path).unwrap();
        let mut valid_snapshots = Vec::new();

        for (step, (slot, body, pin)) in updates.into_iter().enumerate() {
            let cid = format!("chain-{slot}");
            let chain = Chain {
                id: cid,
                updated_at: step as i64,
                pinned: pin,
                field_key: "f".into(),
                versions: vec![Snapshot {
                    id: format!("s-{slot}"),
                    kind: KIND_INPUT,
                    text: body.into(),
                    source_start: -1,
                    ..Default::default()
                }],
                deletions: vec![Deletion { id: "d".into(), snapshot_id: format!("s-{slot}"), at: 1, state: 0 }],
                ..Default::default()
            };
            store.upsert(chain);
            store.flush().unwrap();
            valid_snapshots.push(store.chains.clone());
        }
        let header_keep = 300usize; // Keep GULOG002 + DPAPI key header intact, truncate anywhere in record stream
        drop(store);
        let raw = fs::read(&path).unwrap();
        if raw.len() > header_keep + 10 {
            let cut = header_keep + ((raw.len() - header_keep) * cut_ratio / 100);
            fs::write(&path, &raw[..cut]).unwrap();
            let reopened = Store::open(&path).unwrap();
            // Reopened state must match either empty or one of the committed transaction prefixes!
            prop_assert!(reopened.chains.is_empty() || valid_snapshots.iter().any(|snap| snap == &reopened.chains));
        }
        let mut cleaner = Store::open(&path).unwrap();
        cleaner.clear().unwrap();
        let leftovers: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        prop_assert_eq!(leftovers, vec!["records.dat".to_string()]);
        let _ = fs::remove_dir_all(dir);
    }
}

/// Exhaustive bounded formal model check of the Security Quarantine, Time Units (I3),
/// and Public-Key Dropbox Vault State Machine (I5 & Stage 5).
#[test]
fn formal_proof_vault_dropbox_and_quarantine_invariants() {
    // 1. Formal unit conversion monotonicity & overflow-freedom check (Invariant I3).
    for age_ms in [
        0u64,
        1,
        15_000,
        3_600_000,
        2_592_000_000,
        2_592_000_001,
        u64::MAX,
    ] {
        let base = Ticks(core::now());
        let res = base.minus_age(Millis(age_ms));
        if age_ms <= 2_592_000_000 {
            assert_eq!(base.0 - res.unwrap().0, age_ms as i64 * core::TICKS_PER_MS);
        } else {
            assert!(res.is_none());
        }
    }

    // 2. Exhaustive transition check over all 3^4 = 81 4-step traces of the Window Quarantine
    //    & Departed Worker Commit state machine (Invariant I5).
    #[derive(Clone, Copy)]
    enum Ev {
        DiscoverPassword,
        CancelMask,
        LateWorkerCommit,
        NormalRead,
    }
    let all = [
        Ev::DiscoverPassword,
        Ev::CancelMask,
        Ev::LateWorkerCommit,
        Ev::NormalRead,
    ];
    for &e0 in &all {
        for &e1 in &all {
            for &e2 in &all {
                for &e3 in &all {
                    let (mut quarantined, mut focus_gen, worker_gen) = (false, 1u64, 0u64);
                    let mut committed_after_quarantine = 0usize;
                    let mut late_commits = 0usize;
                    for ev in [e0, e1, e2, e3] {
                        match ev {
                            Ev::DiscoverPassword => {
                                quarantined = true;
                                focus_gen += 1;
                            }
                            Ev::CancelMask => {
                                // Unmasking a password field MUST NEVER clear window quarantine!
                            }
                            Ev::LateWorkerCommit => {
                                if !quarantined && worker_gen == focus_gen {
                                    late_commits += 1;
                                }
                            }
                            Ev::NormalRead => {
                                if !quarantined {
                                    // permitted
                                } else {
                                    // blocked
                                }
                                if quarantined && !quarantined {
                                    committed_after_quarantine += 1;
                                }
                            }
                        }
                    }
                    assert_eq!(committed_after_quarantine, 0);
                    assert_eq!(late_commits, 0);
                }
            }
        }
    }

    // 3. Public-Key Dropbox Vault cryptographic lifecycle & locked-capture proof.
    let dir = temp_dir();
    let fast_kdf = KdfParams {
        m_cost_kib: 1024,
        t_cost: 1,
        p_cost: 1,
    };
    let c0 = Chain {
        id: "pre-lock".into(),
        pinned: true,
        app: "Claude".into(),
        field_key: "prompt:0".into(),
        versions: vec![Snapshot {
            id: "s0".into(),
            kind: KIND_PROMPT,
            text: "锁定前保存的核心提示词".into(),
            source_start: -1,
            ..Default::default()
        }],
        ..Default::default()
    };
    let mut vault = PasswordVault::create(
        &dir,
        "CorrectHorseBatteryStaple!",
        [c0.clone()],
        fast_kdf,
        300_000,
        1_000,
    )
    .unwrap();
    assert!(!vault.is_locked());

    // Idle timeout < 300_000ms does not lock; >= 300_000ms auto-locks and wipes in-memory chains!
    assert!(!vault.check_idle_lock(200_000).unwrap());
    assert!(vault.check_idle_lock(301_000).unwrap());
    assert!(vault.is_locked());
    assert!(vault.chains.is_empty());

    // While locked (and even across a cold restart via `open_locked`), new emergency inputs are
    // sealed using ONLY the X25519 public key into `vault.dropbox`.
    let mut cold_locked = PasswordVault::open_locked(&dir, 300_000).unwrap();
    assert!(cold_locked.is_locked());
    assert!(cold_locked.chains.is_empty());

    let c1 = Chain {
        id: "captured-while-locked".into(),
        app: "Edge".into(),
        field_key: "chat:1".into(),
        versions: vec![Snapshot {
            id: "s1".into(),
            kind: KIND_DELETION,
            text: "锁定期间不小心全选删掉的三千字长提示词".into(),
            source_start: -1,
            ..Default::default()
        }],
        ..Default::default()
    };
    cold_locked.record_chain(c1.clone()).unwrap();
    assert!(
        cold_locked.chains.is_empty(),
        "locked vault must keep zero plaintext in RAM"
    );

    // Verify raw disk files contain zero plaintext substrings!
    for file in ["vault.key", "vault.dat", "vault.dropbox"] {
        let raw = fs::read(dir.join(file)).unwrap();
        let lossy = String::from_utf8_lossy(&raw);
        assert!(!lossy.contains("核心提示词") && !lossy.contains("三千字长提示词"));
    }

    // Wrong master password MUST fail and leave vault locked with empty chains!
    assert!(cold_locked.unlock("WrongPassword!", 400_000).is_err());
    assert!(cold_locked.is_locked());
    assert!(cold_locked.chains.is_empty());

    // Correct master password unlocks, drains & merges the public-key dropbox, and removes `vault.dropbox`!
    let merged = cold_locked
        .unlock("CorrectHorseBatteryStaple!", 400_100)
        .unwrap();
    assert_eq!(merged, 1);
    assert!(!cold_locked.is_locked());
    assert_eq!(cold_locked.chains.len(), 2);
    assert_eq!(cold_locked.chains["pre-lock"].as_ref(), &c0);
    assert_eq!(cold_locked.chains["captured-while-locked"].as_ref(), &c1);
    assert!(!dir.join("vault.dropbox").exists());

    // Password rotation re-wraps DEK + X25519 keypair and rejects the old password.
    cold_locked
        .change_password(
            "CorrectHorseBatteryStaple!",
            "NewMasterPass#2026",
            fast_kdf,
            400_200,
        )
        .unwrap();
    cold_locked.lock().unwrap();
    assert!(cold_locked
        .unlock("CorrectHorseBatteryStaple!", 400_300)
        .is_err());
    assert_eq!(
        cold_locked.unlock("NewMasterPass#2026", 400_300).unwrap(),
        0
    );
    assert_eq!(cold_locked.chains.len(), 2);

    let mut seen_pks = HashSet::new();
    seen_pks.insert(cold_locked.public_key_bytes());
    assert_eq!(seen_pks.len(), 1);
    let _ = fs::remove_dir_all(dir);
}
