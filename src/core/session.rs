use super::{
    diff::{self, Edit},
    id, text, utf16_len,
};
use std::collections::{HashMap, HashSet};
use unicode_segmentation::UnicodeSegmentation;

#[derive(Clone, Debug)]
struct Run {
    id: String,
    start: usize,
    len: usize,
    observed: Option<u64>,
    typed: bool,
}

#[derive(Clone, Default, Debug)]
struct Origins(Vec<Run>);

impl Origins {
    fn fresh(n: usize, observed: Option<u64>) -> Self {
        if n == 0 {
            Self::default()
        } else {
            Self(vec![Run {
                id: id(),
                start: 0,
                len: n,
                observed,
                typed: false,
            }])
        }
    }
    fn slice(&self, start: usize, len: usize) -> Self {
        if len == 0 {
            return Self::default();
        }
        let (mut out, mut pos) = (Self::default(), 0);
        for r in &self.0 {
            let (left, right) = (start.max(pos), (start + len).min(pos + r.len));
            if right > left {
                out.push_run(Run {
                    id: r.id.clone(),
                    start: r.start + left - pos,
                    len: right - left,
                    observed: r.observed,
                    typed: r.typed,
                });
            }
            pos += r.len;
            if pos >= start + len {
                break;
            }
        }
        out
    }
    fn push_run(&mut self, r: Run) {
        if let Some(last) = self.0.last_mut().filter(|l| {
            l.id == r.id
                && l.start + l.len == r.start
                && l.observed == r.observed
                && l.typed == r.typed
        }) {
            last.len += r.len;
        } else {
            self.0.push(r);
        }
    }
    fn append(&mut self, other: &Self) {
        for r in &other.0 {
            self.push_run(r.clone());
        }
    }
    fn single(&self) -> (String, i32) {
        if let [r] = self.0.as_slice() {
            (r.id.clone(), r.start as i32)
        } else {
            (String::new(), -1)
        }
    }
    fn observed(&self) -> Option<u64> {
        let mut min = u64::MAX;
        for r in &self.0 {
            min = min.min(r.observed?);
        }
        (!self.0.is_empty()).then_some(min)
    }
    fn fresh_input(&self, len: usize, now: u64) -> bool {
        !self.0.is_empty()
            && self.0.iter().map(|r| r.len).sum::<usize>() == len
            && self.0.iter().all(|run| {
                run.typed
                    && run
                        .observed
                        .and_then(|at| now.checked_sub(at))
                        .is_some_and(|age| age <= 15_000)
            })
    }
}

#[derive(Clone, Debug)]
pub struct Input {
    pub episode: String,
    pub text: String,
    pub before: String,
    pub after: String,
}

#[derive(Clone, Debug)]
pub struct Deleted {
    pub episode: String,
    pub text: String,
    pub before: String,
    pub after: String,
    pub source: String,
    pub source_start: i32,
    pub input_age: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Typo {
    pub episode: String,
    pub wrong: String,
    pub corrected: String,
    pub before: String,
    pub after: String,
    pub replaces_deletion: Option<String>,
}

#[derive(Default, Debug)]
pub struct Outcome {
    pub inputs: Vec<Input>,
    pub deletions: Vec<Deleted>,
    pub merged_deletions: Vec<DeletionMerge>,
    pub recovered: Vec<String>,
    pub typos: Vec<Typo>,
    pub exact: bool,
    pub baselines: Vec<String>,
}

#[derive(Debug)]
pub struct DeletionMerge {
    pub episode: String,
    pub absorbed: Vec<String>,
    pub added: String,
    pub separate_step: bool,
    pub prepend: bool,
}

#[derive(Clone)]
struct TypoCandidate {
    deletion_episode: String,
    input_episode: String,
    input_start: usize,
    input_end: usize,
    orig_draft_len: usize,
    cursor: usize,
    wrong: Vec<u16>,
    before: String,
    after: String,
    at: u64,
}

#[derive(Clone)]
struct Pending {
    id: String,
    text: Vec<u16>,
    gap: i64,
    origins: Origins,
    known: bool,
    active_group: bool,
    replacement: Vec<u16>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UndoStep {
    pub before: String,
    pub after: String,
}

#[inline]
fn hash_slice(mut h0: u64, mut h1: u64, bytes: &[u8]) -> (u64, u64) {
    let (chunks, rem) = bytes.as_chunks::<16>();
    for c in chunks {
        h0 = (h0 ^ u64::from_le_bytes(c[0..8].try_into().unwrap()))
            .wrapping_mul(0xbf58_476d_1ce4_e5b9);
        h1 = (h1 ^ u64::from_le_bytes(c[8..16].try_into().unwrap()))
            .wrapping_mul(0x94d0_49bb_1331_11eb);
    }
    for (i, &b) in rem.iter().enumerate() {
        h0 = (h0 ^ ((b as u64) << ((i & 7) * 8))).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        h1 = h1.rotate_left(5) ^ (b as u64);
    }
    (h0 ^ (h0 >> 31), h1 ^ (h1 >> 29))
}

#[inline]
fn doc_tag(s: &str) -> (u64, u64) {
    let b = s.as_bytes();
    let (h0, h1) = (b.len() as u64 ^ 0x9e37_79b9_7f4a_7c15, !(b.len() as u64));
    if b.len() <= 4096 {
        return hash_slice(h0, h1, b);
    }
    let (mut a, mut c) = hash_slice(h0, h1, &b[..256]);
    for off in [b.len() / 4, b.len() / 2, (b.len() * 3) / 4, b.len() - 256] {
        (a, c) = hash_slice(a, c, &b[off..off + 256]);
    }
    (a, c)
}

#[derive(Clone, Debug)]
struct UndoPatch {
    byte_start: usize,
    u16_start: usize,
    deleted: String,
    inserted: String,
    before_u16: usize,
    after_u16: usize,
    after_len: usize,
    after_tag: (u64, u64),
}

impl UndoPatch {
    fn matches_after(&self, s: &str) -> bool {
        s.len() == self.after_len
            && s.is_char_boundary(self.byte_start)
            && s[self.byte_start..].starts_with(&self.inserted)
            && doc_tag(s) == self.after_tag
    }
    fn reconstruct_before(&self, after: &str) -> String {
        let mut out = String::with_capacity(after.len() - self.inserted.len() + self.deleted.len());
        out.push_str(&after[..self.byte_start]);
        out.push_str(&self.deleted);
        out.push_str(&after[self.byte_start + self.inserted.len()..]);
        out
    }
}

#[derive(Default)]
pub struct Undo {
    steps: Vec<UndoPatch>,
    last_op: Option<(usize, usize, usize)>,
    at: u64,
    characters: usize,
}

impl Undo {
    pub fn break_group(&mut self) {
        self.last_op = None;
    }
    pub fn clear(&mut self) {
        *self = Self::default();
    }
    pub fn len(&self) -> usize {
        self.steps.len()
    }
    pub fn is_empty(&self) -> bool {
        self.steps.is_empty()
    }
    pub fn observe(&mut self, before: &str, after: &str, now: u64) {
        if before == after {
            return;
        }
        let (hb, end_a, end_b) = diff::quick_utf8(before, after);
        let u16_start = utf16_len(&before[..hb]);
        let del_u16 = utf16_len(&before[hb..end_a]);
        let ins_u16 = utf16_len(&after[hb..end_b]);
        let tail_u16 = utf16_len(&before[end_a..]);
        let same_chain = self.steps.last().is_some_and(|s| s.matches_after(before));
        self.record_patch(
            hb,
            u16_start,
            &before[hb..end_a],
            &after[hb..end_b],
            del_u16,
            ins_u16,
            u16_start + del_u16 + tail_u16,
            u16_start + ins_u16 + tail_u16,
            after,
            now,
            same_chain,
        );
    }
    #[allow(clippy::too_many_arguments)]
    fn record_patch(
        &mut self,
        hb: usize,
        u16_start: usize,
        del_str: &str,
        ins_str: &str,
        del_u16: usize,
        ins_u16: usize,
        before_u16: usize,
        after_u16: usize,
        after: &str,
        now: u64,
        same_chain: bool,
    ) {
        let after_tag = doc_tag(after);
        let joins = same_chain
            && now.saturating_sub(self.at) <= 800
            && self.last_op.is_some_and(|(ls, ld, li)| {
                (ld == 0 && del_u16 == 0 && u16_start == ls + li)
                    || (li == 0 && ins_u16 == 0 && (u16_start == ls || u16_start + del_u16 == ls))
            });
        if joins {
            let s = self.steps.last_mut().unwrap();
            self.characters = self.characters - s.after_u16 + after_u16;
            if del_u16 == 0 {
                s.inserted.push_str(ins_str);
            } else if hb == s.byte_start {
                s.deleted.push_str(del_str);
            } else {
                s.byte_start = hb;
                s.u16_start = u16_start;
                s.deleted.insert_str(0, del_str);
            }
            s.after_u16 = after_u16;
            s.after_len = after.len();
            s.after_tag = after_tag;
        } else {
            self.steps.push(UndoPatch {
                byte_start: hb,
                u16_start,
                deleted: del_str.to_owned(),
                inserted: ins_str.to_owned(),
                before_u16,
                after_u16,
                after_len: after.len(),
                after_tag,
            });
            self.characters += before_u16 + after_u16;
        }
        self.last_op = Some((u16_start, del_u16, ins_u16));
        self.at = now;
        while self.steps.len() > 1 && (self.steps.len() > 100 || self.characters > 2_000_000) {
            let s = self.steps.remove(0);
            self.characters -= s.before_u16 + s.after_u16;
        }
    }
    pub fn peek(&self, current: &str) -> Option<UndoStep> {
        let last = self.steps.last().filter(|s| s.matches_after(current))?;
        Some(UndoStep {
            before: last.reconstruct_before(current),
            after: current.to_owned(),
        })
    }
    pub fn complete(&mut self, step: &UndoStep, actual: &str) -> bool {
        let ok = actual == step.before
            && self.steps.last().is_some_and(|p| {
                p.matches_after(&step.after) && p.reconstruct_before(&step.after) == step.before
            });
        if !ok {
            return false;
        }
        let s = self.steps.pop().unwrap();
        self.characters -= s.before_u16 + s.after_u16;
        self.break_group();
        true
    }
}

pub struct Session {
    pub current: String,
    pub undo: Undo,
    pub composing: bool,
    pub exact: bool,
    current_units: usize,
    origins: Origins,
    pending: Vec<Pending>,
    last: u64,
    input: Option<String>,
    input_start: usize,
    input_end: usize,
    typo_candidate: Option<TypoCandidate>,
    composing_draft: Option<(String, u64)>,
    undo_synced: bool,
}

impl Session {
    pub fn new(existing: &str) -> Self {
        let mut current = String::with_capacity(existing.len() + 64);
        current.push_str(existing);
        let current_units = utf16_len(existing);
        Self {
            current,
            undo: Undo::default(),
            composing: false,
            exact: true,
            current_units,
            origins: Origins::fresh(current_units, None),
            pending: vec![],
            last: 0,
            input: None,
            input_start: 0,
            input_end: 0,
            typo_candidate: None,
            composing_draft: None,
            undo_synced: false,
        }
    }
    pub fn break_group(&mut self) {
        self.input = None;
        self.input_end = 0;
        self.typo_candidate = None;
        self.composing_draft = None;
        for p in &mut self.pending {
            p.active_group = false;
        }
        self.undo.break_group();
    }
    pub fn prime(&mut self, text: &str, keep_undo: bool) {
        let undo = if keep_undo {
            std::mem::take(&mut self.undo)
        } else {
            Undo::default()
        };
        *self = Self::new(text);
        self.undo = undo;
    }
    pub fn observe(&mut self, next: &str, composing: bool, now: u64) -> Outcome {
        self.observe_with_typing(next, composing, now, false)
    }
    pub fn observe_with_typing(
        &mut self,
        next: &str,
        composing: bool,
        now: u64,
        typed: bool,
    ) -> Outcome {
        let mut out = Outcome {
            exact: true,
            ..Default::default()
        };
        if composing {
            if next.is_empty() {
                if let Some((comp_text, comp_at)) = self.composing_draft.take() {
                    if now.saturating_sub(comp_at) <= 5_000
                        && utf16_len(&comp_text) > self.current_units
                    {
                        self.composing = false;
                        let mut pre =
                            self.observe_with_typing(&comp_text, false, comp_at.min(now), false);
                        let post = self.observe_with_typing(next, false, now, typed);
                        pre.inputs.extend(post.inputs);
                        pre.deletions.extend(post.deletions);
                        pre.merged_deletions.extend(post.merged_deletions);
                        pre.recovered.extend(post.recovered);
                        pre.typos.extend(post.typos);
                        pre.baselines.extend(post.baselines);
                        pre.exact &= post.exact;
                        return pre;
                    }
                }
            }
            self.composing = true;
            if next.trim().is_empty() || next == self.current {
                self.composing_draft = None;
            } else if next.encode_utf16().any(is_cjk_u16)
                || utf16_len(next).saturating_sub(self.current_units) >= 4
            {
                self.composing_draft = Some((next.to_owned(), now));
            }
            return out;
        }
        let committed = self.composing;
        self.composing = false;
        if let Some((comp_text, comp_at)) = self.composing_draft.take() {
            if committed
                && next.is_empty()
                && now.saturating_sub(comp_at) <= 5_000
                && utf16_len(&comp_text) > self.current_units
            {
                let mut pre = self.observe_with_typing(&comp_text, false, comp_at.min(now), false);
                let post = self.observe_with_typing(next, false, now, typed);
                pre.inputs.extend(post.inputs);
                pre.deletions.extend(post.deletions);
                pre.merged_deletions.extend(post.merged_deletions);
                pre.recovered.extend(post.recovered);
                pre.typos.extend(post.typos);
                pre.baselines.extend(post.baselines);
                pre.exact &= post.exact;
                return pre;
            }
        }

        let started = std::time::Instant::now();
        let span =
            diff::between_spans_known(&self.current, next, 4000, Some(self.current_units), true);
        if span.unchanged {
            return out;
        }
        let elapsed = started.elapsed();
        crate::metrics::record("diff", None, elapsed, 0, 0);
        if span.diff.coarse {
            crate::metrics::record("diff_coarse", None, elapsed, 0, 0);
        }

        {
            let mid_prev = &self.current[span.head..self.current.len() - span.tail];
            let mid_next = &next[span.head..next.len() - span.tail];
            let (qh, qe_a, qe_b) = diff::quick_utf8(mid_prev, mid_next);
            let hb = span.head + qh;
            let end_a = span.head + qe_a;
            let end_b = span.head + qe_b;
            let head_units = span.win_offset_units + utf16_len(&self.current[span.win_start..hb]);
            let del_u16 = utf16_len(&self.current[hb..end_a]);
            let ins_u16 = utf16_len(&next[hb..end_b]);
            let same_chain = self.undo_synced
                || self
                    .undo
                    .steps
                    .last()
                    .is_some_and(|s| s.matches_after(&self.current));
            self.undo.record_patch(
                hb,
                head_units,
                &self.current[hb..end_a],
                &next[hb..end_b],
                del_u16,
                ins_u16,
                span.prev_units,
                span.next_units,
                next,
                now,
                same_chain,
            );
            self.undo_synced = true;
        }

        let mut d = span.diff;
        self.exact = d.exact;
        if !d.exact {
            let prev = std::mem::replace(&mut self.current, next.to_owned());
            self.current_units = span.next_units;
            self.pending.clear();
            self.input_end = 0;
            self.input = None;
            self.typo_candidate = None;
            self.origins = Origins::fresh(span.next_units, None);
            out.exact = false;
            out.baselines.extend([prev, next.to_owned()]);
            return out;
        }
        // Coincidental 1-2 character overlap across two unrelated sentences (when neither prefix nor suffix matches)
        // must be treated as one whole replacement instead of shattering into single-character noise fragments.
        if !d.coarse
            && d.edits.len() > 1
            && span.head == 0
            && span.tail == 0
            && span.prev_units >= 4
            && span.next_units >= 4
            && d.edits.iter().any(|e| !e.deleted.is_empty())
            && d.edits.iter().any(|e| !e.inserted.is_empty())
        {
            let mut prev_pos = 0usize;
            let mut max_keep = 0usize;
            let mut total_keep = 0usize;
            for e in &d.edits {
                let keep = e.start.saturating_sub(prev_pos);
                max_keep = max_keep.max(keep);
                total_keep += keep;
                prev_pos = e.end();
            }
            let tail_keep = span.prev_units.saturating_sub(prev_pos);
            max_keep = max_keep.max(tail_keep);
            total_keep += tail_keep;
            if max_keep <= 2 && total_keep * 4 < span.prev_units.max(span.next_units) {
                d.edits = vec![Edit {
                    start: 0,
                    new_start: 0,
                    deleted: super::units(&self.current),
                    inserted: super::units(next),
                    ambiguous: false,
                }];
            }
        }

        let only_inserted = !d.coarse
            && match d.edits.as_slice() {
                [] => true,
                [e] => {
                    let h = diff::prefix(&e.deleted, &e.inserted);
                    h + diff::suffix(&e.deleted, &e.inserted, h) == e.deleted.len()
                }
                edits => {
                    let (first, last) = (&edits[0], edits.last().unwrap());
                    let bs = diff::utf16_to_byte(
                        &self.current,
                        span.win_start,
                        span.win_offset_units,
                        first.start,
                    );
                    let be = diff::utf16_to_byte(&self.current, bs, first.start, last.end());
                    let nbs = diff::utf16_to_byte(
                        next,
                        span.win_start,
                        span.win_offset_units,
                        first.new_start,
                    );
                    let nbe = diff::utf16_to_byte(next, nbs, first.new_start, last.new_end());
                    let ua: Vec<u16> = self.current[bs..be].encode_utf16().collect();
                    let ub: Vec<u16> = next[nbs..nbe].encode_utf16().collect();
                    let h = diff::prefix(&ua, &ub);
                    h + diff::suffix(&ua, &ub, h) == ua.len()
                }
            };
        let mixed = d.edits.len() > 1
            && d.edits.iter().any(|e| !e.deleted.is_empty())
            && d.edits.iter().any(|e| !e.inserted.is_empty());

        let mut restored = HashMap::new();
        if !self.pending.is_empty() && !mixed {
            let match_start = std::time::Instant::now();
            for (i, e) in d
                .edits
                .iter()
                .enumerate()
                .filter(|(_, e)| !e.inserted.is_empty() && !e.ambiguous)
            {
                let candidates: Vec<_> = self
                    .pending
                    .iter()
                    .filter(|p| p.known && p.gap == e.start as i64 && p.replacement == e.deleted)
                    .collect();
                if candidates.is_empty() {
                    continue;
                }
                let matches: Vec<_> = candidates
                    .iter()
                    .filter_map(|p| unique(&p.text, &e.inserted).map(|n| (*p, n)))
                    .collect();
                if matches.len() == 1 {
                    let (p, n) = matches[0];
                    restored.insert(i, p.origins.slice(n, e.inserted.len()));
                    if p.text == e.inserted {
                        out.recovered.push(p.id.clone());
                    }
                } else if matches.is_empty() {
                    let anchors: HashSet<_> = candidates
                        .iter()
                        .filter_map(|p| {
                            let (s, start) = p.origins.single();
                            (!s.is_empty()).then_some(())?;
                            Some((s, start as i64 - unique(&e.inserted, &p.text)? as i64))
                        })
                        .collect();
                    if anchors.len() != 1 {
                        continue;
                    }
                    let (s, start) = anchors.into_iter().next().unwrap();
                    if start < 0 {
                        continue;
                    }
                    let start = start as usize;
                    let mut members: Vec<_> = self
                        .pending
                        .iter()
                        .filter(|p| p.known && p.origins.single().0 == s)
                        .collect();
                    members.sort_by_key(|p| p.origins.single().1);
                    let (mut covered, mut valid) = (0, true);
                    for p in &members {
                        let ps = p.origins.single().1 as usize;
                        let (l, r) = (
                            ps.max(start),
                            (ps + p.text.len()).min(start + e.inserted.len()),
                        );
                        if r <= l {
                            continue;
                        }
                        if l > start + covered
                            || e.inserted[l - start..r - start] != p.text[l - ps..r - ps]
                        {
                            valid = false;
                            break;
                        }
                        covered = covered.max(r - start);
                    }
                    if valid && covered == e.inserted.len() {
                        restored.insert(
                            i,
                            Origins(vec![Run {
                                id: s,
                                start,
                                len: covered,
                                observed: None,
                                typed: false,
                            }]),
                        );
                        out.recovered.extend(
                            members
                                .iter()
                                .filter(|p| {
                                    let ps = p.origins.single().1 as usize;
                                    ps >= start && ps + p.text.len() <= start + covered
                                })
                                .map(|p| p.id.clone()),
                        );
                    }
                }
            }
            if self.pending.len() >= 32 {
                crate::metrics::record(
                    "recover_match",
                    None,
                    match_start.elapsed(),
                    self.pending.len() as u64,
                    0,
                );
            }
        }

        // A deletion closes the old version, but the surviving range still belongs
        // to this draft. A later rewrite must include the unmodified text on both sides.
        let in_draft = !d.coarse
            && self.input_start < self.input_end
            && d.edits
                .iter()
                .all(|e| e.start >= self.input_start && e.end() <= self.input_end);
        let draft_end = if in_draft {
            self.input_end + span.next_units - span.prev_units
        } else {
            0
        };
        let pure_delete = !d.coarse && d.edits.iter().all(|e| e.inserted.is_empty());
        let mut new_pending = vec![];
        let (mut prev_byte_cur, mut prev_u16_cur) = (span.win_start, span.win_offset_units);
        let mut next_typo_candidate: Option<TypoCandidate> = None;
        let mut same_version = only_inserted;
        let mut single_edit_was_deletion = false;
        // Compact multi-sub-edit changes inside the same word or short phrase (e.g. "hte" -> "the",
        // "在接在厉" -> "再接再厉") are evaluated over their bounding span when at most 2 inner units stay unchanged.
        if in_draft && self.input.is_some() && mixed && now.saturating_sub(self.last) <= 4_000 {
            let (first, last) = (&d.edits[0], d.edits.last().unwrap());
            let span_del = last.end() - first.start;
            let total_del: usize = d.edits.iter().map(|e| e.deleted.len()).sum();
            if span_del.saturating_sub(total_del) <= 2
                && self
                    .origins
                    .slice(first.start, span_del)
                    .observed()
                    .is_some_and(|obs| now.saturating_sub(obs) <= 15_000)
            {
                let left = diff::utf16_to_byte(
                    &self.current,
                    span.win_start,
                    span.win_offset_units,
                    first.start,
                );
                let right = diff::utf16_to_byte(&self.current, left, first.start, last.end());
                let old = &self.current[left..right];
                let new = &next[left..next.len() - (self.current.len() - right)];
                let (old_u, new_u) = (super::units(old), super::units(new));
                if !ime_commit(&Edit {
                    start: first.start,
                    new_start: first.new_start,
                    deleted: old_u.clone(),
                    inserted: new_u.clone(),
                    ambiguous: false,
                }) && is_correction(
                    &old_u,
                    &new_u,
                    self.input_end - self.input_start,
                    last.end() == self.input_end,
                ) {
                    out.typos.push(Typo {
                        episode: id(),
                        wrong: old.to_owned(),
                        corrected: new.to_owned(),
                        before: diff::context_before_at(&self.current, left),
                        after: diff::context_after_at(&self.current, right),
                        replaces_deletion: None,
                    });
                    same_version = true;
                }
            }
        }
        let skip_deletions = same_version;
        for e in d
            .edits
            .iter()
            .filter(|e| !skip_deletions && !e.deleted.is_empty())
        {
            let mut origins = self.origins.slice(e.start, e.deleted.len());
            let b_start = diff::utf16_to_byte(&self.current, prev_byte_cur, prev_u16_cur, e.start);
            let b_end = diff::utf16_to_byte(&self.current, b_start, e.start, e.end());
            prev_byte_cur = b_end;
            prev_u16_cur = e.end();
            if !d.coarse && !committed && ime_commit(e) && origins.fresh_input(e.deleted.len(), now)
            {
                if d.edits.len() == 1
                    && in_draft
                    && self.input.is_some()
                    && now.saturating_sub(self.last) <= 4_000
                {
                    same_version = true;
                }
                continue;
            }
            // A whole replacement may hide a clear between reads.
            if in_draft
                && self.input.is_some()
                && d.edits.len() == 1
                && e.deleted.len() < self.current_units
                && !e.inserted.is_empty()
                && !ime_commit(e)
                && now.saturating_sub(self.last) <= 4_000
                && origins
                    .observed()
                    .is_some_and(|obs| now.saturating_sub(obs) <= 15_000)
                && is_correction(
                    &e.deleted,
                    &e.inserted,
                    self.input_end - self.input_start,
                    e.end() == self.input_end,
                )
            {
                out.typos.push(Typo {
                    episode: id(),
                    wrong: text(&e.deleted),
                    corrected: text(&e.inserted),
                    before: diff::context_before_at(&self.current, b_start),
                    after: diff::context_after_at(&self.current, b_end),
                    replaces_deletion: None,
                });
                same_version = true;
                continue;
            }
            let mut deleted = e.deleted.clone();
            let mut known = !e.ambiguous && !mixed;
            let mut episode = id();
            let mut merged_prior = false;
            // Position-based deletion merge: combine pure deletions that touch or bridge active pending deletion gaps
            // in the same session, regardless of whether the user paused > 2.5s between backspaces.
            if pure_delete {
                let hit_indices: Vec<usize> = self
                    .pending
                    .iter()
                    .enumerate()
                    .filter(|(_, p)| {
                        p.active_group
                            && p.gap >= 0
                            && p.replacement.is_empty()
                            && p.gap >= e.start as i64
                            && p.gap <= e.end() as i64
                    })
                    .map(|(idx, _)| idx)
                    .collect();
                if !hit_indices.is_empty() {
                    let mut priors: Vec<Pending> = Vec::with_capacity(hit_indices.len());
                    for idx in hit_indices.into_iter().rev() {
                        priors.push(self.pending.remove(idx));
                    }
                    priors.sort_by_key(|p| p.gap);
                    let first_prior_gap = priors[0].gap as usize;
                    let mut combined_text = Vec::with_capacity(
                        e.deleted.len() + priors.iter().map(|p| p.text.len()).sum::<usize>(),
                    );
                    let mut combined_origins = Origins::default();
                    let mut cur = e.start;
                    let mut absorbed = Vec::new();
                    for (pi, prior) in priors.into_iter().enumerate() {
                        let seg = (prior.gap as usize).saturating_sub(cur);
                        if seg > 0 {
                            let off = cur - e.start;
                            combined_text.extend_from_slice(&e.deleted[off..off + seg]);
                            combined_origins.append(&origins.slice(off, seg));
                        }
                        combined_text.extend_from_slice(&prior.text);
                        combined_origins.append(&prior.origins);
                        known &= prior.known;
                        if pi == 0 {
                            episode = prior.id;
                        } else {
                            absorbed.push(prior.id);
                        }
                        cur = prior.gap as usize;
                    }
                    let tail = e.end().saturating_sub(cur);
                    if tail > 0 {
                        let off = cur - e.start;
                        combined_text.extend_from_slice(&e.deleted[off..off + tail]);
                        combined_origins.append(&origins.slice(off, tail));
                    }
                    let added = text(&e.deleted);
                    let multi_grapheme = added.graphemes(true).nth(1).is_some();
                    let bridges_both_sides = absorbed.is_empty()
                        && first_prior_gap > e.start
                        && first_prior_gap < e.end();
                    out.merged_deletions.push(DeletionMerge {
                        episode: episode.clone(),
                        separate_step: !absorbed.is_empty()
                            || now.saturating_sub(self.last) > 2_500
                            || multi_grapheme
                            || bridges_both_sides,
                        prepend: absorbed.is_empty() && e.end() == first_prior_gap,
                        absorbed,
                        added,
                    });
                    deleted = combined_text;
                    origins = combined_origins;
                    merged_prior = true;
                }
            }
            let (source, source_start) = if known {
                origins.single()
            } else {
                (String::new(), -1)
            };
            let before = diff::context_before_at(&self.current, b_start);
            let after = diff::context_after_at(&self.current, b_end);
            out.deletions.push(Deleted {
                episode: episode.clone(),
                text: text(&deleted),
                before: before.clone(),
                after: after.clone(),
                source,
                source_start,
                input_age: if known {
                    origins.observed().and_then(|v| now.checked_sub(v))
                } else {
                    None
                },
            });
            if d.edits.len() == 1 && e.inserted.is_empty() {
                single_edit_was_deletion = true;
                // A confirmed empty field (or clearing the entire active draft) can be the boundary
                // between two sent messages. Track pure in-draft deletions (including trailing
                // punctuation/spaces and multi-word backspaces) and evaluate once replacement arrives.
                if in_draft
                    && !next.is_empty()
                    && draft_end > self.input_start
                    && !d.coarse
                    && !has_digit_or_newline(&deleted)
                    && origins
                        .observed()
                        .is_some_and(|obs| now.saturating_sub(obs) <= 15_000)
                {
                    if merged_prior {
                        if let Some(mut cand) = self.typo_candidate.take() {
                            if cand.deletion_episode == episode
                                && now.saturating_sub(cand.at) <= 4_000
                                && e.start >= cand.input_start
                                && e.end() <= cand.input_end
                                && deleted.len() < cand.orig_draft_len
                            {
                                cand.wrong = deleted.clone();
                                cand.cursor = e.new_start;
                                cand.input_end -= e.deleted.len();
                                cand.before = before;
                                cand.after = after;
                                cand.at = now;
                                next_typo_candidate = Some(cand);
                            }
                        }
                    } else if let Some(inp) = &self.input {
                        let orig_draft_len = self.input_end.saturating_sub(self.input_start);
                        if now.saturating_sub(self.last) <= 4_000 && deleted.len() < orig_draft_len
                        {
                            next_typo_candidate = Some(TypoCandidate {
                                deletion_episode: episode.clone(),
                                input_episode: inp.clone(),
                                input_start: self.input_start,
                                input_end: self.input_end - e.deleted.len(),
                                orig_draft_len,
                                cursor: e.new_start,
                                wrong: deleted.clone(),
                                before,
                                after,
                                at: now,
                            });
                        }
                    }
                }
            }
            if !d.coarse {
                new_pending.push(Pending {
                    id: episode,
                    text: deleted,
                    gap: e.new_start as i64,
                    origins,
                    known,
                    active_group: pure_delete,
                    replacement: e.inserted.clone(),
                });
            }
        }
        if single_edit_was_deletion {
            self.typo_candidate = next_typo_candidate;
        } else if !d.edits.iter().any(|e| !e.inserted.is_empty()) {
            self.typo_candidate = None;
        }

        for p in &mut self.pending {
            // Keep restoration evidence, but never bridge deletions across new writing.
            p.active_group &= pure_delete;
            if p.gap < 0 {
                continue;
            }
            let mut shift = 0;
            for e in &d.edits {
                let (s, end) = (e.start as i64, e.end() as i64);
                if (s < p.gap && p.gap < end)
                    || (!e.inserted.is_empty() && s == p.gap)
                    || (!p.replacement.is_empty()
                        && s < p.gap + p.replacement.len() as i64
                        && end > p.gap)
                {
                    p.gap = -1;
                    break;
                }
                if end <= p.gap {
                    shift += e.inserted.len() as i64 - e.deleted.len() as i64;
                }
            }
            if p.gap >= 0 {
                p.gap += shift;
            }
        }
        if !out.recovered.is_empty() {
            self.pending.retain(|p| !out.recovered.contains(&p.id));
        }
        self.pending.extend(new_pending);
        if self.pending.len() > 5000 {
            self.pending.drain(..self.pending.len() - 5000);
        }

        let (mut mapped, mut cursor) = (Origins::default(), 0);
        let fast_adjacent_input = self.input.is_some() && now.saturating_sub(self.last) <= 2500;
        let input_end = self.input_end;
        let fast_continues_tail = |e: &Edit| {
            d.edits.len() == 1
                && e.deleted.is_empty()
                && fast_adjacent_input
                && e.start == input_end
        };
        let pure_in_draft_insert = in_draft && self.input.is_some() && only_inserted;
        for (i, e) in d.edits.iter().enumerate() {
            mapped.append(&self.origins.slice(cursor, e.start - cursor));
            if !e.inserted.is_empty() {
                if let Some(mut origin) = restored.remove(&i) {
                    for run in &mut origin.0 {
                        run.typed = false;
                    }
                    mapped.append(&origin);
                } else {
                    let is_typed = typed
                        && !committed
                        && d.edits.len() == 1
                        && e.deleted.is_empty()
                        && e.inserted.len() == 1;
                    if let Some(last) = mapped
                        .0
                        .last_mut()
                        .filter(|r| is_typed && r.typed && fast_continues_tail(e))
                    {
                        last.len += 1;
                    } else if let Some(last) = mapped.0.last_mut().filter(|r| {
                        !is_typed
                            && !r.typed
                            && pure_in_draft_insert
                            && d.edits.len() == 1
                            && e.deleted.is_empty()
                            && e.start == input_end
                            && r.observed
                                .is_some_and(|at| now.saturating_sub(at) <= 15_000)
                    }) {
                        last.len += e.inserted.len();
                    } else {
                        let mut origin = Origins::fresh(
                            e.inserted.len(),
                            (is_typed || (!mixed && !d.coarse)).then_some(now),
                        );
                        origin.0[0].typed = is_typed;
                        mapped.append(&origin);
                    }
                }
            }
            cursor = e.end();
        }
        mapped.append(&self.origins.slice(cursor, span.prev_units - cursor));
        self.origins = mapped;

        if in_draft && !pure_delete {
            let mut episode = self.input.take().filter(|_| same_version);
            let mut deferred_cand = false;
            if let ([e], Some(mut cand)) = (d.edits.as_slice(), self.typo_candidate.take()) {
                if e.deleted.is_empty()
                    && now.saturating_sub(cand.at) <= 4_000
                    && e.start == cand.cursor
                    && !out.recovered.contains(&cand.deletion_episode)
                {
                    if !has_word_unit(&e.inserted)
                        && cand.wrong.starts_with(&e.inserted)
                        && e.inserted.len() < cand.wrong.len()
                    {
                        // Leading punctuation/space retyped first before the replacement words arrive.
                        cand.wrong.drain(..e.inserted.len());
                        cand.cursor += e.inserted.len();
                        cand.input_end += e.inserted.len();
                        cand.at = now;
                        self.typo_candidate = Some(cand);
                        self.input_end = draft_end;
                        deferred_cand = true;
                    } else if is_correction(
                        &cand.wrong,
                        &e.inserted,
                        cand.orig_draft_len,
                        cand.cursor == cand.input_end,
                    ) {
                        episode = Some(cand.input_episode);
                        self.pending.retain(|p| p.id != cand.deletion_episode);
                        out.typos.push(Typo {
                            episode: id(),
                            wrong: text(&cand.wrong),
                            corrected: text(&e.inserted),
                            before: cand.before,
                            after: cand.after,
                            replaces_deletion: Some(cand.deletion_episode),
                        });
                    }
                }
            }
            if !deferred_cand {
                // Rebuild the affected draft once, even for a replacement split into
                // many edits. Reusing the episode is reserved for a proven continuation.
                let (sb, su) = if self.input_start >= span.win_offset_units {
                    (span.win_start, span.win_offset_units)
                } else {
                    (0, 0)
                };
                let left = diff::utf16_to_byte(next, sb, su, self.input_start);
                let right = diff::utf16_to_byte(next, left, self.input_start, draft_end);
                let input = Input {
                    episode: episode.unwrap_or_else(id),
                    text: next[left..right].to_owned(),
                    before: diff::context_before_at(next, left),
                    after: diff::context_after_at(next, right),
                };
                self.input = Some(input.episode.clone());
                self.input_end = draft_end;
                out.inputs.push(input);
            }
        } else {
            self.input = None;
            self.input_end = if pure_delete { draft_end } else { 0 };
            let (mut byte, mut units) = (span.win_start, span.win_offset_units);
            for e in d.edits.iter().filter(|e| !e.inserted.is_empty()) {
                self.typo_candidate = None;
                if d.coarse && e.inserted.len() > 65_536 {
                    out.baselines.push(next.to_owned());
                    continue;
                }
                let start = diff::utf16_to_byte(next, byte, units, e.new_start);
                byte = diff::utf16_to_byte(next, start, e.new_start, e.new_end());
                units = e.new_end();
                let input = Input {
                    episode: id(),
                    text: next[start..byte].to_owned(),
                    before: diff::context_before_at(next, start),
                    after: diff::context_after_at(next, byte),
                };
                if d.edits.len() == 1 {
                    self.input_start = e.new_start;
                    self.input_end = e.new_end();
                    self.input = Some(input.episode.clone());
                }
                out.inputs.push(input);
            }
        }

        let prev_mid_end = self.current.len() - span.tail;
        let next_mid = &next[span.head..next.len() - span.tail];
        if self.current.len() - (prev_mid_end - span.head) + next_mid.len()
            > self.current.capacity()
        {
            self.current.reserve(next_mid.len() + 64);
        }
        self.current
            .replace_range(span.head..prev_mid_end, next_mid);
        self.current_units = span.next_units;

        self.last = now;
        out
    }
}

fn unique(haystack: &[u16], part: &[u16]) -> Option<usize> {
    if part.is_empty() || part.len() > haystack.len() {
        return None;
    }
    let mut found = haystack
        .windows(part.len())
        .enumerate()
        .filter(|(_, w)| *w == part)
        .map(|(i, _)| i);
    let first = found.next()?;
    found.next().is_none().then_some(first)
}

fn ime_commit(e: &Edit) -> bool {
    if e.deleted.is_empty() || e.deleted.len() > 40 {
        return false;
    }
    e.inserted.iter().copied().any(is_cjk_u16)
        && (e
            .deleted
            .iter()
            .all(|c| matches!(*c, 97..=122 | 39 | 0x2019 | 0xfc | 32))
            || e.deleted.iter().all(|c| (0x3040..=0x30ff).contains(c)))
}

#[inline]
fn is_cjk_u16(c: u16) -> bool {
    matches!(c, 0x4e00..=0x9fff | 0x3400..=0x4dbf | 0x3040..=0x30ff | 0xac00..=0xd7af | 0xf900..=0xfaff)
}

#[inline]
fn has_digit_or_newline(units: &[u16]) -> bool {
    units
        .iter()
        .any(|&c| matches!(c, 10 | 13 | 48..=57 | 0xff10..=0xff19))
}

#[inline]
fn has_word_unit(units: &[u16]) -> bool {
    units
        .iter()
        .any(|&c| is_cjk_u16(c) || matches!(c, 65..=90 | 97..=122 | 0xc0..=0x024f))
}

/// Proportional phrase-level in-draft correction rule:
/// merges multi-character / multi-word edits (including trailing spaces or inline punctuation)
/// when a meaningful draft stem survives (`surviving >= 2 && deleted <= surviving + 2`),
/// while preserving distinct top-level versions for numeric edits, multiline edits, full rewrites,
/// and long (>8 CJK / >16 Latin units) deletions.
#[inline]
fn is_correction(deleted: &[u16], inserted: &[u16], draft_units: usize, at_end: bool) -> bool {
    if deleted.is_empty()
        || inserted.is_empty()
        || deleted == inserted
        || deleted.len() >= draft_units
        || has_digit_or_newline(deleted)
        || has_digit_or_newline(inserted)
        || !has_word_unit(deleted)
        || !has_word_unit(inserted)
    {
        return false;
    }
    let has_cjk =
        deleted.iter().copied().any(is_cjk_u16) || inserted.iter().copied().any(is_cjk_u16);
    let (max_del, max_infix_ins) = if has_cjk { (8, 12) } else { (16, 20) };
    if deleted.len() > max_del || (!at_end && inserted.len() > max_infix_ins) {
        return false;
    }
    let surviving = draft_units - deleted.len();
    if surviving == 1 {
        (deleted.len() == 1 && inserted.len() <= 3)
            || (!has_cjk
                && deleted.len() <= 2
                && inserted.len() <= 3
                && deleted.iter().any(|c| inserted.contains(c)))
    } else {
        deleted.len() <= surviving + 2
    }
}
