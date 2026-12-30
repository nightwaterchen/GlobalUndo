//! Multi-layered stress input tests proving zero text loss across:
//! 1. High-frequency mixed Chinese/English/Emoji typing, typo corrections, and accidental deletions.
//! 2. 128 KiB huge documents with coarse-diff fallback, baseline thresholds, and mid/tail edits.
//! 3. Multi-field interleaved capture, log compaction, tiered pruning, and locked X25519 vault dropbox.
//! 4. Adversarial chaotic fuzzing of Session/Engine boundaries (deleting across input_start, loops, composing).
use global_undo::{
    backend::History,
    core::{
        self,
        engine::Engine,
        model::*,
        ranking,
        session::Session,
        store::Store,
        vault::{KdfParams, PasswordVault},
        TICKS_PER_MS, TICKS_PER_SEC,
    },
};
use std::{collections::HashSet, fs, path::PathBuf, sync::Arc, time::Instant};
use unicode_segmentation::UnicodeSegmentation;

fn temp_dir(tag: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!("globalundo-stress-{tag}-{}", core::id()));
    fs::create_dir_all(&p).unwrap();
    p
}

struct XorShift64(u64);
impl XorShift64 {
    fn new(seed: u64) -> Self {
        Self(seed.max(1))
    }
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    fn range(&mut self, n: usize) -> usize {
        (self.next() as usize) % n
    }
}

#[test]
fn stress_1_high_frequency_mixed_typing_typos_and_deletions_never_lose_text() {
    let dir = temp_dir("mixed");
    let path = dir.join("records.dat");
    let base_ticks = core::now();
    let mut engine = Engine::new(Store::open(&path).unwrap());
    let field = Field {
        key: "stress:main".into(),
        app: "Antigravity".into(),
        title: "长提示词压力测试".into(),
        label: "chat-input".into(),
    };
    let mut session = Session::new("");
    let mut clock = 1_000u64;
    let mut expected_inputs = Vec::new();
    let mut expected_deletions = Vec::new();
    let mut expected_typos = 0usize;
    let mut total_ops = 0usize;

    let mut step = |session: &mut Session,
                    engine: &mut Engine,
                    next: &str,
                    composing: bool,
                    dt: u64,
                    typed: bool| {
        clock += dt;
        total_ops += 1;
        let out = session.observe_with_typing(next, composing, clock, typed);
        let at = base_ticks + clock as i64 * TICKS_PER_MS;
        engine.observe(&field, out, at).unwrap();
    };

    // 60 rich rounds (~3,000+ edits) covering English typos, Chinese IME typos, emoji, multiline deletions,
    // full wipes, and abandoned short deletions.
    for round in 0..60usize {
        session.break_group();
        let mut doc = String::new();
        step(&mut session, &mut engine, &doc, false, 5_100, false);

        // A. Type a sentence with TWO embedded typos (English backspace + Chinese IME wrong-char) -> must merge cleanly!
        let prefix = format!("第{round:02}轮提示词：");
        doc.push_str(&prefix);
        step(&mut session, &mut engine, &doc, false, 120, false);

        // English typo: "helol" -> backspace "l","o" -> "lo"
        for ch in ["h", "e", "l", "o", "l"] {
            doc.push_str(ch);
            step(&mut session, &mut engine, &doc, false, 80, true);
        }
        doc.pop();
        step(&mut session, &mut engine, &doc, false, 90, true);
        doc.pop();
        step(&mut session, &mut engine, &doc, false, 90, true);
        for ch in ["l", "o", " "] {
            doc.push_str(ch);
            step(&mut session, &mut engine, &doc, false, 80, true);
        }
        expected_typos += 1;

        // Chinese IME wrong char: "天起" -> backspace "起" -> composing "q" -> commit "气" -> continue with emoji
        doc.push_str("今天天起");
        step(&mut session, &mut engine, &doc, false, 150, false);
        doc.pop();
        step(&mut session, &mut engine, &doc, false, 120, true);
        let mut comp = doc.clone();
        comp.push('q');
        step(&mut session, &mut engine, &comp, true, 100, true);
        doc.push('气');
        step(&mut session, &mut engine, &doc, false, 120, false);
        expected_typos += 1;

        // Fast transposition typo: "teh" -> "the" in one poll tick
        doc.push_str(" teh");
        step(&mut session, &mut engine, &doc, false, 120, true);
        doc.truncate(doc.len() - 3);
        doc.push_str("the");
        step(&mut session, &mut engine, &doc, false, 120, true);
        expected_typos += 1;

        let tail = format!(" 关键结论👩‍💻e\u{0301}#{round:02}。");
        doc.push_str(&tail);
        step(&mut session, &mut engine, &doc, false, 120, false);

        let expected_sentence = format!("{prefix}hello 今天天气 the{tail}");
        assert_eq!(doc, expected_sentence);
        expected_inputs.push(expected_sentence.clone());

        // B. Alternate accidental deletion patterns that MUST NEVER be lost!
        match round % 4 {
            0 => {
                // Full Ctrl+A wipe of the whole prompt!
                doc.clear();
                step(&mut session, &mut engine, &doc, false, 200, true);
                expected_deletions.push(expected_sentence);
            }
            1 => {
                // Large (>12 char) accidental deletion of the tail
                let cut = doc.find("今天天气").unwrap();
                let removed = doc[cut..].to_owned();
                doc.truncate(cut);
                step(&mut session, &mut engine, &doc, false, 200, true);
                expected_deletions.push(removed);
            }
            2 => {
                // Multiline deletion (contains \n, even if short!)
                let extra = format!("\n补充段落{round:02}\n核心约束");
                doc.push_str(&extra);
                step(&mut session, &mut engine, &doc, false, 150, false);
                let cut = doc.len() - extra.len();
                doc.truncate(cut);
                step(&mut session, &mut engine, &doc, false, 200, true);
                expected_deletions.push(extra);
            }
            _ => {
                // Short 5-char deletion WITHOUT retyping (abandoned via break_group) -> MUST survive!
                let secret_num = format!("85{round:03}");
                doc.push_str(&secret_num);
                step(&mut session, &mut engine, &doc, false, 150, true);
                let cut = doc.len() - secret_num.len();
                doc.truncate(cut);
                step(&mut session, &mut engine, &doc, false, 150, true);
                session.break_group();
                expected_deletions.push(secret_num);
            }
        }
        if round % 15 == 14 {
            engine.store.flush().unwrap();
        }
    }

    assert!(
        total_ops >= 1200,
        "expected heavy edit count, got {total_ops}"
    );
    engine.store.flush().unwrap();

    // Verify full persistence after reopen from encrypted disk log.
    let reopened = Store::open(&path).unwrap();
    let all_items = core::history_from(reopened.chains.values().map(Arc::as_ref));

    let input_texts: Vec<&str> = all_items
        .iter()
        .filter(|i| i.snapshot.kind == KIND_INPUT)
        .map(|i| i.snapshot.text.as_ref())
        .collect();
    for sentence in &expected_inputs {
        assert!(
            input_texts.iter().any(|t| t.contains(sentence.as_str())),
            "merged correct sentence missing after typo stress: {sentence}"
        );
    }

    let del_texts: Vec<&str> = all_items
        .iter()
        .filter(|i| i.snapshot.kind == KIND_DELETION)
        .map(|i| i.snapshot.text.as_ref())
        .collect();
    for del in &expected_deletions {
        assert!(
            del_texts
                .iter()
                .any(|t| *t == del.as_str() || t.contains(del.as_str())),
            "CRITICAL DATA LOSS: expected deletion missing from store: {del:?}"
        );
    }

    let typo_count = all_items
        .iter()
        .filter(|i| i.snapshot.kind == KIND_TYPO)
        .count();
    assert_eq!(
        typo_count, 0,
        "typo tracking is archived (expected {expected_typos} corrections merged)"
    );

    // Front recommendations must NEVER contain KIND_TYPO.
    let recs = ranking::recommendations(
        &all_items,
        base_ticks + (clock + 1000) as i64 * TICKS_PER_MS,
    );
    assert!(recs.iter().all(|r| r.item.snapshot.kind != KIND_TYPO));

    let summary = ranking::summarize_typos(all_items.iter());
    assert_eq!(summary.total, 0);

    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn stress_2_huge_document_128kb_rapid_edits_and_coarse_fallback_zero_loss() {
    let dir = temp_dir("huge");
    let path = dir.join("records.dat");
    let base_ticks = core::now();
    let mut engine = Engine::new(Store::open(&path).unwrap());
    let field = Field {
        key: "stress:huge".into(),
        app: "Code".into(),
        title: "128KB 文档压测".into(),
        label: "editor".into(),
    };

    // Build a ~128 KiB mixed CJK / Emoji / ASCII document.
    let unit = "这是长文档压力测试段落，包含中文、English_12345 与组合表情👨‍👩‍👧‍👦。\n";
    let mut doc = unit.repeat(1450);
    assert!(doc.len() > 120 * 1024);

    let mut session = Session::new(&doc);
    engine.baseline(&field, &doc, base_ticks);
    let mut clock = 1_000u64;
    let started = Instant::now();

    // 1. Typo correction at the VERY END of a 128 KiB document (exercises win_offset_units > 0!).
    for s in ["h", "e", "l", "o", "l"] {
        doc.push_str(s);
        clock += 60;
        let out = session.observe_with_typing(&doc, false, clock, true);
        engine
            .observe(&field, out, base_ticks + clock as i64 * TICKS_PER_MS)
            .unwrap();
    }
    doc.pop();
    clock += 60;
    let out = session.observe_with_typing(&doc, false, clock, true);
    engine
        .observe(&field, out, base_ticks + clock as i64 * TICKS_PER_MS)
        .unwrap();
    doc.pop();
    clock += 60;
    let out = session.observe_with_typing(&doc, false, clock, true);
    engine
        .observe(&field, out, base_ticks + clock as i64 * TICKS_PER_MS)
        .unwrap();
    for s in ["l", "o", "完成"] {
        doc.push_str(s);
        clock += 60;
        let out = session.observe_with_typing(&doc, false, clock, true);
        engine
            .observe(&field, out, base_ticks + clock as i64 * TICKS_PER_MS)
            .unwrap();
    }

    // 2. Rapid middle edits across 120 iterations (typing + deleting in middle of 128 KiB doc).
    let mid = doc.char_indices().nth(doc.chars().count() / 2).unwrap().0;
    for i in 0..120usize {
        let marker = format!("【中段标记{i:03}】");
        doc.insert_str(mid, &marker);
        clock += 40;
        let out = session.observe_with_typing(&doc, false, clock, true);
        engine
            .observe(&field, out, base_ticks + clock as i64 * TICKS_PER_MS)
            .unwrap();
    }

    // 3. Coarse diff fallback (> 4000 graphemes replaced at once) -> MUST preserve all deleted text!
    let coarse_start = doc.char_indices().nth(100).unwrap().0;
    let coarse_end = doc.char_indices().nth(5200).unwrap().0;
    let coarse_removed = doc[coarse_start..coarse_end].to_owned();
    doc.replace_range(coarse_start..coarse_end, "粗粒度替换短文本");
    clock += 100;
    let out = session.observe(&doc, false, clock);
    assert!(out.exact);
    assert!(
        out.deletions.iter().any(|d| d.text == coarse_removed),
        "coarse diff replacement must preserve all 5,100 deleted chars verbatim"
    );
    engine
        .observe(&field, out, base_ticks + clock as i64 * TICKS_PER_MS)
        .unwrap();

    // 4. Giant 70,000-char paste (> 65,536 threshold) -> triggers baseline without losing prior deletions.
    let giant = "巨".repeat(70_000);
    doc.push_str(&giant);
    clock += 100;
    let out = session.observe(&doc, false, clock);
    assert!(out.exact);
    engine
        .observe(&field, out, base_ticks + clock as i64 * TICKS_PER_MS)
        .unwrap();

    // 5. Undo stack unwinds cleanly even on 128 KiB+ documents.
    let step = session.undo.peek(&doc).expect("undo step must exist");
    assert_eq!(step.before.len(), doc.len() - giant.len());

    let elapsed = started.elapsed();
    engine.store.flush().unwrap();
    let reopened = Store::open(&path).unwrap();
    let items = core::history_from(reopened.chains.values().map(Arc::as_ref));
    assert!(
        items
            .iter()
            .any(|i| i.snapshot.kind == KIND_INPUT && i.snapshot.text.as_ref() == "hello完成"),
        "tail typo merge on 128 KiB doc must survive intact"
    );
    assert!(
        items.iter().any(|i| i.snapshot.kind == KIND_DELETION && i.snapshot.text.as_ref() == coarse_removed),
        "5,100-char coarse deletion must survive disk reopen"
    );
    assert!(
        !items.iter().any(|i| i.snapshot.kind == KIND_TYPO
            && i.snapshot.text.as_ref() == "ol"
            && i.snapshot.corrected == "lo"),
        "typo records are archived and must not be stored"
    );
    assert!(
        elapsed.as_secs() < 15,
        "128 KiB stress took too long: {elapsed:?}"
    );

    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn stress_3_multifield_interleaved_compaction_pruning_and_locked_vault_dropbox() {
    let dir = temp_dir("multifield");
    let path = dir.join("records.dat");
    let now = core::now();
    let mut engine = Engine::new(Store::open(&path).unwrap());

    let apps = [
        "WeChat",
        "msedge",
        "Notepad",
        "Code",
        "WPS",
        "Claude",
        "powershell",
        "Antigravity",
    ];
    let mut sessions: Vec<(Field, Session, String)> = apps
        .iter()
        .enumerate()
        .map(|(i, app)| {
            (
                Field {
                    key: format!("field-{i}"),
                    app: (*app).into(),
                    title: format!("窗口-{app}"),
                    label: "input".into(),
                },
                Session::new(""),
                String::new(),
            )
        })
        .collect();

    // Save 3 pinned favorites (including clipboard) and record usage counts.
    let fav_clip = engine
        .save_prompt("核心置顶剪贴板提示词：绝不能被淘汰。", "剪贴板", now)
        .unwrap();
    for _ in 0..7 {
        assert!(engine.record_use(&fav_clip));
    }

    let mut rng = XorShift64::new(0x2026_1211_cafe_babe);
    let mut clock = 1_000u64;
    let mut critical_deletions = HashSet::new();

    // 1,600 interleaved operations across 8 apps with frequent window switches + periodic flushes/compaction.
    for iter in 0..1600usize {
        let idx = rng.range(sessions.len());
        let (field, session, doc) = &mut sessions[idx];
        clock += 120;
        let at = now + clock as i64 * TICKS_PER_MS;

        match rng.range(5) {
            0 | 1 => {
                // Append fresh text
                let chunk = format!("片段{iter:04}测试正文。");
                doc.push_str(&chunk);
                let out = session.observe_with_typing(doc, false, clock, false);
                engine.observe(field, out, at).unwrap();
            }
            2 if doc.chars().count() >= 25 => {
                // Delete a 15-char chunk -> must be captured as KIND_DELETION
                let start = doc.char_indices().rev().nth(14).unwrap().0;
                let removed = doc[start..].to_owned();
                doc.truncate(start);
                let out = session.observe_with_typing(doc, false, clock, true);
                engine.observe(field, out, at).unwrap();
                if iter >= 1530 {
                    critical_deletions.insert(removed);
                }
            }
            3 => {
                // Make and immediately fix a typo
                doc.push_str("错字");
                let o1 = session.observe_with_typing(doc, false, clock, false);
                engine.observe(field, o1, at).unwrap();
                doc.pop();
                clock += 80;
                let o2 = session.observe_with_typing(doc, false, clock, true);
                engine
                    .observe(field, o2, now + clock as i64 * TICKS_PER_MS)
                    .unwrap();
                doc.push('对');
                clock += 80;
                let o3 = session.observe_with_typing(doc, false, clock, false);
                engine
                    .observe(field, o3, now + clock as i64 * TICKS_PER_MS)
                    .unwrap();
            }
            _ => {
                // Simulate switching window away
                session.break_group();
                clock += 3_000;
            }
        }
        if iter % 100 == 99 {
            engine.store.flush().unwrap();
        }
    }

    let clip_latest = engine
        .record_clipboard(
            "最新剪贴板内容：必须按时间倒序保留。",
            "Antigravity",
            now + (clock + 1_000) as i64 * TICKS_PER_MS,
        )
        .unwrap();

    // Exercise reverse-chronological pruning under tight cap (cap = 120): pinned favorite + newest records MUST survive!
    let prune_at = now + (clock + 5_000) as i64 * TICKS_PER_MS;
    engine.prune(30, 120, prune_at);
    engine.store.flush().unwrap();

    let reopened = Store::open(&path).unwrap();
    assert!(
        reopened.chains.contains_key(&fav_clip),
        "pinned favorite must survive heavy pruning"
    );
    assert!(
        reopened.chains.contains_key(&clip_latest),
        "latest clipboard must survive reverse-chronological pruning"
    );
    assert_eq!(reopened.chains[&fav_clip].use_count, 7);

    let items: Arc<[Item]> = core::history_from(reopened.chains.values().map(Arc::as_ref)).into();
    let history = History::new(items.clone(), prune_at);
    assert!(
        history.apps.iter().all(|a| a.0 != "剪贴板") && history.clipboard_count > 0,
        "clipboard lives in its own tab under multi-app load"
    );

    for del in &critical_deletions {
        assert!(
            items.iter().any(|i| i.snapshot.kind == KIND_DELETION
                && i.snapshot.text.as_ref().contains(del.as_str())),
            "recent unrecovered deletion must survive tiered prune: {del:?}"
        );
    }

    // Locked PasswordVault X25519 dropbox high-volume stress: 300 sealed chains while locked -> 0 lost after unlock!
    let vault_dir = dir.join("vault");
    let params = KdfParams {
        m_cost_kib: 1024,
        t_cost: 1,
        p_cost: 1,
    };
    let initial: Vec<_> = reopened.chains.values().map(|c| (**c).clone()).collect();
    let mut vault =
        PasswordVault::create(&vault_dir, "stress-pass", initial, params, 0, 1_000).unwrap();
    vault.lock().unwrap();
    assert!(vault.is_locked());

    let mut dropbox_ids = Vec::new();
    for i in 0..300usize {
        let cid = format!("locked-stress-{i:03}");
        let kind = match i % 4 {
            0 => KIND_DELETION,
            1 => KIND_INPUT,
            2 => KIND_PROMPT,
            _ => KIND_TYPO,
        };
        let chain = Chain {
            id: cid.clone(),
            created_at: prune_at + i as i64 * TICKS_PER_SEC,
            updated_at: prune_at + i as i64 * TICKS_PER_SEC,
            pinned: kind == KIND_PROMPT,
            use_count: if kind == KIND_PROMPT {
                (i % 5) as u32
            } else {
                0
            },
            last_used_at: 0,
            category: String::new(),
            app: if kind == KIND_PROMPT {
                "剪贴板".into()
            } else {
                "WeChat".into()
            },
            title: "锁定时写入压测".into(),
            field: "input".into(),
            field_key: format!("locked:{i}"),
            versions: vec![Snapshot {
                id: cid.clone(),
                kind,
                created_at: prune_at + i as i64 * TICKS_PER_SEC,
                seen_at: prune_at + i as i64 * TICKS_PER_SEC,
                text: format!("锁定时抢救内容-{i:03}").into(),
                corrected: if kind == KIND_TYPO {
                    format!("改后-{i:03}")
                } else {
                    String::new()
                },
                app: if kind == KIND_PROMPT {
                    "剪贴板".into()
                } else {
                    "WeChat".into()
                },
                source_start: -1,
                ..Default::default()
            }],
            deletions: vec![],
        };
        vault.seal_to_dropbox(&chain).unwrap();
        dropbox_ids.push((cid, kind));
    }

    let merged = vault.unlock("stress-pass", 5_000).unwrap();
    assert_eq!(
        merged, 300,
        "all 300 locked-state dropbox records must merge cleanly"
    );
    for (cid, kind) in dropbox_ids {
        let c = vault
            .chains
            .get(&cid)
            .expect("sealed chain missing after unlock");
        assert_eq!(c.versions[0].kind, kind);
        if kind == KIND_TYPO {
            assert!(!c.versions[0].corrected.is_empty());
        }
    }

    fs::remove_dir_all(dir).unwrap();
}

fn multiset_covered(needle: &str, haystack: &str) -> bool {
    let mut counts: std::collections::HashMap<char, isize> = std::collections::HashMap::new();
    for c in haystack.chars() {
        *counts.entry(c).or_insert(0) += 1;
    }
    for c in needle.chars() {
        let e = counts.entry(c).or_insert(0);
        *e -= 1;
        if *e < 0 {
            return false;
        }
    }
    true
}

#[test]
fn stress_4_adversarial_chaotic_fuzz_never_panics_or_loses_guarded_deletions() {
    let mut rng = XorShift64::new(0xdead_beef_9876_5432);
    let tokens = [
        "a",
        "b",
        "l",
        "o",
        " ",
        "\n",
        "\r\n",
        "中",
        "文",
        "起",
        "气",
        "天",
        "😀",
        "👩‍💻",
        "e\u{0301}",
        "重要内容不能丢掉的长片段",
    ];
    let field = Field {
        key: "fuzz".into(),
        app: "FuzzApp".into(),
        title: "Fuzz".into(),
        label: "edit".into(),
    };
    let base_ticks = core::now();

    for trial in 0..100usize {
        let mut engine = Engine::new(Store::in_memory(Default::default()));
        let mut doc = "预存基准原文：这段已有文字删除后绝不允许被误吞。\n".to_owned();
        let mut session = Session::new(&doc);
        engine.baseline(&field, &doc, base_ticks);
        let mut clock = 100u64;
        let mut guarded_episodes: Vec<(String, String)> = Vec::new();

        for step_idx in 0..150usize {
            let dt = match rng.range(4) {
                0 => 40,
                1 => 200,
                2 => 1800,
                _ => 5000,
            };
            clock += dt;
            let prev = doc.clone();
            let char_bounds: Vec<usize> = doc
                .grapheme_indices(true)
                .map(|(b, _)| b)
                .chain(Some(doc.len()))
                .collect();
            let n_chars = char_bounds.len() - 1;
            let op = rng.range(7);
            let mut large_removed: Option<String> = None;

            let typed = match op {
                0 | 1 => {
                    // Insert at end or random char boundary
                    let pos = if op == 0 {
                        doc.len()
                    } else {
                        char_bounds[rng.range(char_bounds.len())]
                    };
                    let tok = tokens[rng.range(tokens.len())];
                    doc.insert_str(pos, tok);
                    tok.encode_utf16().count() == 1
                }
                2 if n_chars > 0 => {
                    // Single/short backspace at end
                    let cut_chars = (1 + rng.range(3)).min(n_chars);
                    let pos = char_bounds[n_chars - cut_chars];
                    doc.truncate(pos);
                    true
                }
                3 if n_chars > 14 => {
                    // Guaranteed large (>12 UTF-16) deletion -> MUST be captured immediately and never superseded!
                    let del_len = (14 + rng.range(16)).min(n_chars);
                    let start_c = rng.range(n_chars - del_len + 1);
                    let (b0, b1) = (char_bounds[start_c], char_bounds[start_c + del_len]);
                    let removed = doc[b0..b1].to_owned();
                    doc.replace_range(b0..b1, "");
                    if core::utf16_len(&removed) > 12 {
                        large_removed = Some(removed);
                    }
                    true
                }
                4 if n_chars > 4 => {
                    // Replace a short span (typo-like or cross-boundary)
                    let span_c = (1 + rng.range(3)).min(n_chars);
                    let start_c = rng.range(n_chars - span_c + 1);
                    let (b0, b1) = (char_bounds[start_c], char_bounds[start_c + span_c]);
                    let rep = tokens[rng.range(tokens.len() - 1)];
                    doc.replace_range(b0..b1, rep);
                    true
                }
                5 => {
                    // IME composing transient frame (does not change committed doc)
                    let mut tmp = doc.clone();
                    tmp.push_str("ni");
                    let out = session.observe_with_typing(&tmp, true, clock, true);
                    assert!(
                        out.inputs.is_empty() && out.deletions.is_empty() && out.typos.is_empty()
                    );
                    continue;
                }
                _ => {
                    session.break_group();
                    continue;
                }
            };

            let out = session.observe_with_typing(&doc, false, clock, typed);
            if let Some(removed) = large_removed {
                assert!(
                    !out.deletions.is_empty(),
                    "trial {trial} step {step_idx}: >12-char deletion emitted no deletion! removed={removed:?}"
                );
                let combined: String = out.deletions.iter().map(|d| d.text.as_str()).collect();
                assert!(
                    multiset_covered(&removed, &combined),
                    "trial {trial} step {step_idx}: removed={removed:?} not covered by {:?}",
                    out.deletions
                );
                for d in &out.deletions {
                    guarded_episodes.push((d.episode.clone(), d.text.clone()));
                }
            }
            engine
                .observe(&field, out, base_ticks + clock as i64 * TICKS_PER_MS)
                .unwrap();
            assert_eq!(
                session.current, doc,
                "session.current drifted on trial {trial} step {step_idx}"
            );
            if doc != prev {
                let peek = session
                    .undo
                    .peek(&doc)
                    .expect("undo must track every changed state");
                assert_eq!(peek.after, doc);
            }
        }

        // Verify EVERY guarded >12 UTF-16 deletion episode STILL lives in store (never superseded by any later typo!).
        for (ep, removed) in &guarded_episodes {
            let found = engine
                .store
                .chains
                .values()
                .flat_map(|c| &c.versions)
                .any(|s| {
                    s.kind == KIND_DELETION
                        && s.event_id == *ep
                        && multiset_covered(removed, &s.text)
                });
            assert!(
                found,
                "trial {trial}: guarded >12-char deletion episode {ep} was later overwritten or deleted! removed={removed:?}"
            );
        }
    }
}

#[test]
fn stress_5_real_win32_edit_cross_process_headless_zero_loss() {
    use global_undo::platform::desktop as d;
    use std::{
        os::windows::process::CommandExt,
        process::{Command as Process, Stdio},
        thread,
        time::Duration,
    };
    use windows::Win32::{
        Foundation::{LPARAM, WPARAM},
        UI::WindowsAndMessaging::{PostMessageW, SendMessageW, WM_CLOSE, WM_SETTEXT},
    };

    #[derive(serde::Deserialize)]
    struct FixtureInfo {
        window: isize,
        edit: isize,
        pid: u32,
    }

    let dir = temp_dir("win32-crossproc");
    let info_path = dir.join("fixture.json");
    let mut child = Process::new(env!("CARGO_BIN_EXE_global-undo"))
        .args(["--fixture", info_path.to_str().unwrap()])
        .creation_flags(0x0800_0000)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(10);
    let info: FixtureInfo = loop {
        if let Ok(bytes) = fs::read(&info_path) {
            if let Ok(parsed) = serde_json::from_slice(&bytes) {
                break parsed;
            }
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for cross-process Win32 fixture"
        );
        thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(child.id(), info.pid);

    let set_edit = |text: &str| {
        let wide = d::wide(text);
        unsafe {
            SendMessageW(
                d::hwnd(info.edit),
                WM_SETTEXT,
                Some(WPARAM(0)),
                Some(LPARAM(wide.as_ptr() as isize)),
            );
        }
    };

    let log_path = dir.join("records.dat");
    let mut engine = Engine::new(Store::open(&log_path).unwrap());
    let field = Field {
        key: format!("win32-stress:{}", info.edit),
        app: "fixture-edit".into(),
        title: "跨进程真实 Win32 Edit 压测".into(),
        label: "Edit".into(),
    };
    let base_ticks = core::now();
    let mut session = Session::new("");
    let mut clock = 100u64;

    let push_and_capture = |session: &mut Session,
                            engine: &mut Engine,
                            clock: &mut u64,
                            text: &str,
                            dt: u64,
                            typed: bool| {
        set_edit(text);
        let observed =
            d::read_native(info.edit, info.pid).expect("cross-process WM_GETTEXT read failed");
        assert_eq!(observed, text, "Win32 cross-process Edit text mismatch");
        *clock += dt;
        let out = session.observe_with_typing(&observed, false, *clock, typed);
        engine
            .observe(&field, out, base_ticks + *clock as i64 * TICKS_PER_MS)
            .unwrap();
    };

    // 1. 20 rounds of real cross-process typing + Chinese/English typo corrections + accidental wipes.
    let mut expected_wipes = Vec::new();
    for r in 0..20usize {
        session.break_group();
        clock += 4_000;
        push_and_capture(&mut session, &mut engine, &mut clock, "", 50, false);

        let mut cur = format!("跨进程第{r:02}轮：helol");
        push_and_capture(&mut session, &mut engine, &mut clock, &cur, 80, true);
        cur.pop();
        push_and_capture(&mut session, &mut engine, &mut clock, &cur, 80, true);
        cur.pop();
        push_and_capture(&mut session, &mut engine, &mut clock, &cur, 80, true);
        cur.push_str("lo 今天天起");
        push_and_capture(&mut session, &mut engine, &mut clock, &cur, 90, false);
        cur.pop();
        push_and_capture(&mut session, &mut engine, &mut clock, &cur, 90, true);
        cur.push_str("气真好👩‍💻！");
        push_and_capture(&mut session, &mut engine, &mut clock, &cur, 90, false);

        let full = format!("跨进程第{r:02}轮：hello 今天天气真好👩‍💻！");
        assert_eq!(cur, full);

        // Full accidental wipe!
        push_and_capture(&mut session, &mut engine, &mut clock, "", 120, true);
        expected_wipes.push(full);
    }

    // 2. Real Win32 Edit large 28 KB text write & accidental wipe across process boundary.
    session.break_group();
    clock += 4_000;
    let large_doc = "真实跨进程长文防丢稿压力测试段😀。\r\n".repeat(480);
    push_and_capture(
        &mut session,
        &mut engine,
        &mut clock,
        &large_doc,
        100,
        false,
    );
    push_and_capture(&mut session, &mut engine, &mut clock, "", 150, true);

    engine.store.flush().unwrap();

    // Cleanly close external fixture process.
    unsafe {
        let _ = PostMessageW(Some(d::hwnd(info.window)), WM_CLOSE, WPARAM(0), LPARAM(0));
    }
    let exit_until = Instant::now() + Duration::from_secs(3);
    while child.try_wait().ok().flatten().is_none() && Instant::now() < exit_until {
        thread::sleep(Duration::from_millis(20));
    }
    if child.try_wait().ok().flatten().is_none() {
        let _ = child.kill();
    }
    let _ = child.wait();

    // Reopen encrypted records.dat from disk and verify ZERO loss!
    let reopened = Store::open(&log_path).unwrap();
    let versions: Vec<&Snapshot> = reopened.chains.values().flat_map(|c| &c.versions).collect();
    for wipe in &expected_wipes {
        assert!(
            versions
                .iter()
                .any(|v| v.kind == KIND_DELETION && v.text.as_ref() == wipe.as_str()),
            "cross-process wiped prompt missing from disk: {wipe}"
        );
    }
    assert!(
        versions
            .iter()
            .any(|v| v.kind == KIND_DELETION && v.text.as_ref() == large_doc.as_str()),
        "cross-process 28 KB deleted text missing from disk"
    );
    let typo_hits = versions.iter().filter(|v| v.kind == KIND_TYPO).count();
    assert_eq!(typo_hits, 0, "typo tracking is archived");

    fs::remove_dir_all(dir).unwrap();
}
