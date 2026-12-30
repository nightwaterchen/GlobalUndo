use super::{
    diff,
    model::{typo_display_pair, Item, SharedSnapshot, TextMeta},
    strip_exe, text, units, utf16_len, KIND_BASELINE, KIND_CLIPBOARD, KIND_DELETION, KIND_INPUT,
    KIND_PROMPT, KIND_TYPO, TICKS_PER_MS, TICKS_PER_SEC,
};
use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
};
use unicode_segmentation::UnicodeSegmentation;

#[derive(Clone)]
pub struct Rank {
    pub item: Item,
    pub weight: f64,
    pub recent_input: bool,
    pub reason: &'static str,
}

#[inline]
fn fnv_bytes(mut h: u64, bytes: &[u8]) -> u64 {
    for &b in bytes {
        h = (h ^ b as u64).wrapping_mul(1099511628211);
    }
    h ^ 0xff
}

#[inline]
fn fnv_lower_ascii(mut h: u64, s: &str) -> u64 {
    for &b in s.as_bytes() {
        h = (h ^ b.to_ascii_lowercase() as u64).wrapping_mul(1099511628211);
    }
    h ^ 0xff
}

fn hash_formats(mut h: u64, formats: Option<&super::ClipFormats>) -> u64 {
    if let Some(f) = formats {
        h = fnv_bytes(h ^ 0x4854_4d4c, &f.html);
        h = fnv_bytes(h ^ 0x5254_4631, &f.rtf);
        for file in &f.files {
            h = fnv_bytes(h ^ 0x4649_4c45, file.as_bytes());
        }
    }
    h
}

fn same_app(a: &str, b: &str) -> bool {
    let (sa, sb) = (strip_exe(a), strip_exe(b));
    if sa.is_ascii() && sb.is_ascii() {
        sa.eq_ignore_ascii_case(sb)
    } else {
        sa.to_lowercase() == sb.to_lowercase()
    }
}

fn meta_of(snap: &SharedSnapshot) -> &TextMeta {
    snap.0
         .1
        .get_or_init(|| compute_meta(&snap.0 .0.text, &snap.0 .0.app))
}

fn compute_meta(raw_text: &str, app: &str) -> TextMeta {
    TextMeta {
        text_hash: fnv_bytes(14695981039346656037, raw_text.as_bytes()),
        app_hash: fnv_lower_ascii(14695981039346656037, strip_exe(app)),
    }
}

const NEAR_DEDUP_GAP: i64 = 300 * TICKS_PER_SEC;

#[inline]
fn normalized_text_key(s: &str) -> Cow<'_, str> {
    if !s.contains('\r') && !s.ends_with('\n') {
        return Cow::Borrowed(s);
    }
    let owned = if s.contains('\r') {
        s.replace("\r\n", "\n").replace('\r', "\n")
    } else {
        s.to_owned()
    };
    let trimmed = owned.trim_end_matches('\n');
    if trimmed.is_empty() {
        Cow::Borrowed(s)
    } else if trimmed.len() == owned.len() {
        Cow::Owned(owned)
    } else {
        Cow::Owned(trimmed.to_owned())
    }
}

#[inline]
fn content_hash(item: &Item) -> u64 {
    let s = &item.snapshot;
    let norm = normalized_text_key(&s.text);
    let mut h = if matches!(norm, Cow::Borrowed(_)) {
        meta_of(&item.snapshot).text_hash
    } else {
        fnv_bytes(14695981039346656037, norm.as_bytes())
    };
    if !s.corrected.is_empty() {
        h = fnv_bytes(h ^ 0x434f_5252, s.corrected.as_bytes());
    }
    if let Some(im) = &s.image {
        h = fnv_bytes(h ^ 0x494d_4731, im.sha256.as_bytes());
    }
    hash_formats(h, s.formats.as_deref())
}

#[inline]
fn same_exact_content(a: &Item, b: &Item) -> bool {
    let a_img = a.snapshot.image.as_ref().map(|im| im.sha256.as_str());
    let b_img = b.snapshot.image.as_ref().map(|im| im.sha256.as_str());
    if a_img != b_img
        || a.snapshot.corrected != b.snapshot.corrected
        || a.snapshot.formats != b.snapshot.formats
    {
        return false;
    }
    if std::sync::Arc::ptr_eq(&a.snapshot.text, &b.snapshot.text)
        || a.snapshot.text == b.snapshot.text
    {
        return true;
    }
    normalized_text_key(&a.snapshot.text) == normalized_text_key(&b.snapshot.text)
}

#[inline]
fn is_near_time(a: &Item, b: &Item) -> bool {
    let gap = NEAR_DEDUP_GAP as u64;
    a.active_at().abs_diff(b.active_at()) <= gap
        || a.snapshot.seen_at.abs_diff(b.snapshot.seen_at) <= gap
}

#[inline]
fn distinct_fav_categories(a: &Item, b: &Item) -> bool {
    a.pinned
        && b.pinned
        && !a.category.is_empty()
        && !b.category.is_empty()
        && a.category != b.category
}

#[inline]
fn decorated(item: &Item) -> bool {
    item.snapshot.sticky_at > 0 || !item.snapshot.label.is_empty()
}

#[inline]
fn distinct_ticket_metadata(a: &Item, b: &Item) -> bool {
    (decorated(a) && (decorated(b) || b.pinned) || decorated(b) && a.pinned)
        && a.snapshot.id != b.snapshot.id
}

#[inline]
fn dedup_rank(item: &Item) -> (bool, i64, bool, u8, u8, usize, u8, i64, i64) {
    let kind_score = match item.snapshot.kind {
        KIND_PROMPT | KIND_DELETION | KIND_INPUT => 3,
        KIND_CLIPBOARD => 2,
        KIND_BASELINE => 1,
        _ => 0,
    };
    let distinct_history = if item.members.is_empty() {
        0
    } else {
        visible_members(item).len()
    };
    (
        decorated(item),
        item.snapshot.sticky_at,
        !item.snapshot.label.is_empty(),
        u8::from(item.pinned),
        kind_score,
        distinct_history,
        u8::from(item.snapshot.input_observed_at.is_some()),
        item.active_at(),
        item.snapshot.seen_at,
    )
}

/// Deduplicates entries that have identical content (normalized line endings / trailing newlines,
/// exact text & image SHA-256) and close timestamps (within `NEAR_DEDUP_GAP`), even across
/// differing `kind` (`KIND_BASELINE` vs `KIND_INPUT` / `KIND_DELETION` / `KIND_CLIPBOARD`),
/// `field_key`, `field`, or `app`. Absorbed duplicates remain in `members` so delete/save/filter
/// operations stay consistent without resurrecting hidden chains.
fn dedup_near_exact(unique: &mut Vec<Cow<'_, Item>>) {
    if unique.len() < 2 {
        return;
    }
    let mut first_at: HashMap<u64, usize> = HashMap::with_capacity(unique.len());
    let mut buckets: HashMap<u64, Vec<usize>> = HashMap::new();
    for (idx, item) in unique.iter().enumerate() {
        let h = content_hash(item);
        if let Some(&first) = first_at.get(&h) {
            buckets.entry(h).or_insert_with(|| vec![first]).push(idx);
        } else {
            first_at.insert(h, idx);
        }
    }
    if buckets.is_empty() {
        return;
    }
    let mut removed = vec![false; unique.len()];
    for mut indices in buckets.into_values() {
        indices.sort_unstable_by(|&a, &b| {
            unique[b]
                .active_at()
                .cmp(&unique[a].active_at())
                .then_with(|| unique[b].snapshot.seen_at.cmp(&unique[a].snapshot.seen_at))
                .then_with(|| unique[a].snapshot.id.cmp(&unique[b].snapshot.id))
        });
        let mut clusters: Vec<usize> = Vec::with_capacity(indices.len());
        for idx in indices {
            let mut matched = None;
            for (slot, &wi) in clusters.iter().enumerate() {
                let (w, cur) = (unique[wi].as_ref(), unique[idx].as_ref());
                if !distinct_fav_categories(w, cur)
                    && !distinct_ticket_metadata(w, cur)
                    && same_exact_content(w, cur)
                    && is_near_time(w, cur)
                {
                    matched = Some((slot, wi));
                    break;
                }
            }
            if let Some((slot, wi)) = matched {
                let (keep_idx, drop_idx) = if dedup_rank(&unique[idx]) > dedup_rank(&unique[wi]) {
                    clusters[slot] = idx;
                    (idx, wi)
                } else {
                    (wi, idx)
                };
                let loser_obs = unique[drop_idx].snapshot.input_observed_at;
                let loser = std::mem::take(unique[drop_idx].to_mut());
                let target = unique[keep_idx].to_mut();
                combine(target, loser);
                if let Some(obs) = loser_obs {
                    target.snapshot.input_observed_at = Some(
                        target
                            .snapshot
                            .input_observed_at
                            .map_or(obs, |cur| cur.max(obs)),
                    );
                }
                removed[drop_idx] = true;
            } else {
                clusters.push(idx);
            }
        }
    }
    let mut rm = removed.into_iter();
    unique.retain(|_| !rm.next().unwrap());
}

/// Returns child members that should be rendered when expanding `item`, hiding near-time
/// exact-content duplicates of the parent or of an already-shown child member.
pub fn visible_members(item: &Item) -> Vec<&Item> {
    distinct_members(item.members.iter().filter(|m| {
        m.snapshot.id != item.snapshot.id && !(same_exact_content(item, m) && is_near_time(item, m))
    }))
}

/// 先筛出命中的子项，再消除同文重影，避免重复项中的旧标题无法搜索。
pub fn distinct_members<'a>(members: impl Iterator<Item = &'a Item>) -> Vec<&'a Item> {
    let mut kept: Vec<&Item> = Vec::new();
    for m in members {
        if kept
            .iter()
            .any(|prev| same_exact_content(prev, m) && is_near_time(prev, m))
        {
            continue;
        }
        kept.push(m);
    }
    kept
}

/// Display card count for a ticket (`1` for a standalone card, or `1 + visible_members.len()`).
pub fn visible_count(item: &Item) -> usize {
    if item.members.is_empty() {
        return 1;
    }
    1 + visible_members(item).len()
}

fn combine(g: &mut Item, other: Item) {
    if g.members.is_empty() {
        g.members.push(g.clone());
    }
    g.pinned |= other.pinned;
    if g.category.is_empty() && !other.category.is_empty() {
        g.category = other.category.clone();
    }
    if g.snapshot.seen_at < other.snapshot.seen_at {
        g.snapshot.seen_at = other.snapshot.seen_at;
    }
    if g.last_used_at < other.last_used_at {
        g.last_used_at = other.last_used_at;
    }
    if other.members.is_empty() {
        g.members.push(other);
    } else {
        g.members.extend(other.members);
    }
}

fn group_cow<'a>(raw: &[&'a Item], timeline: &[Item], day_group: bool) -> Vec<Cow<'a, Item>> {
    if raw.is_empty() {
        return Vec::new();
    }
    let mut ranges: HashMap<(u8, &str, String, &str, &str), Vec<&'a Item>> = HashMap::new();
    let mut staged: Vec<Cow<'a, Item>> = Vec::with_capacity(raw.len());
    for &i in raw {
        if is_display_noise(i) {
            continue;
        }
        let s = &i.snapshot;
        if s.image.is_some()
            || s.formats.is_some()
            || decorated(i)
            || s.source_id.is_empty()
            || s.source_start < 0
            || i.field_key.is_empty()
            || i.pinned
            || i.recovered
        {
            staged.push(Cow::Borrowed(i));
        } else {
            ranges
                .entry((
                    s.kind,
                    &i.field_key,
                    super::process_key(&s.app),
                    &s.field,
                    &s.source_id,
                ))
                .or_default()
                .push(i);
        }
    }
    let has_ranges = !ranges.is_empty();
    for mut items in ranges.into_values() {
        items.sort_by_key(|i| {
            (
                i.snapshot.source_start,
                std::cmp::Reverse(utf16_len(&i.snapshot.text)),
            )
        });
        let mut clusters: Vec<(Item, Vec<u16>)> = Vec::new();
        for item in items {
            let b = units(&item.snapshot.text);
            let item_start = item.snapshot.source_start;
            let mut merged = false;
            for (g, a) in &mut clusters {
                let offset = (item_start - g.snapshot.source_start) as usize;
                let overlap = a.len().saturating_sub(offset).min(b.len());
                if overlap > 0 && a[offset..offset + overlap] == b[..overlap] {
                    combine(g, item.clone());
                    if offset + b.len() > a.len() {
                        a.extend_from_slice(&b[overlap..]);
                        if !g.snapshot.id.starts_with("merged:") {
                            g.snapshot.id = format!("merged:{}", g.snapshot.id);
                        }
                        g.snapshot.text = text(a).into();
                        g.snapshot.context_after = item.snapshot.context_after.clone();
                    }
                    let obs = g
                        .snapshot
                        .input_observed_at
                        .zip(item.snapshot.input_observed_at)
                        .map(|(x, y)| x.min(y));
                    if g.snapshot.input_observed_at != obs {
                        g.snapshot.input_observed_at = obs;
                    }
                    merged = true;
                    break;
                }
            }
            if !merged {
                clusters.push((item.clone(), b));
            }
        }
        for (g, _) in clusters {
            staged.push(Cow::Owned(g));
        }
    }

    // 分组需要用代表票据的时间、标题和上下文继续认稿。来源段出自散列表，
    // 不让遍历次序决定同文代表。其他视图保留原来的顺序。
    if day_group && has_ranges {
        staged.sort_unstable_by(|a, b| {
            b.active_at()
                .cmp(&a.active_at())
                .then_with(|| b.snapshot.seen_at.cmp(&a.snapshot.seen_at))
                .then_with(|| a.snapshot.id.cmp(&b.snapshot.id))
        });
    }
    merge_draft_fragments(&mut staged, timeline);
    second_stage_synthesize(&mut staged);

    // Flat open-addressed linear-probing hash table (single Vec<(u64, u32)>, zero per-bucket allocations).
    let cap = (staged.len() * 2).next_power_of_two().max(16);
    let mask = cap - 1;
    let mut table = vec![(0u64, u32::MAX); cap];
    let mut unique: Vec<Cow<'a, Item>> = Vec::with_capacity(staged.len());

    for item in staged {
        let h = {
            let meta = meta_of(&item.snapshot);
            let s = &item.snapshot;
            let mut h = meta.text_hash ^ (meta.app_hash.rotate_left(13)) ^ (s.kind as u64);
            h = fnv_bytes(h, item.field_key.as_bytes());
            if !s.field.is_empty() {
                h = fnv_bytes(h, s.field.as_bytes());
            }
            if !s.corrected.is_empty() {
                h = fnv_bytes(h, s.corrected.as_bytes());
            }
            if let Some(im) = &s.image {
                h = fnv_bytes(h ^ 0x494d_4731, im.sha256.as_bytes());
            }
            hash_formats(h, s.formats.as_deref())
        };
        let mut pos = (h as usize) & mask;
        loop {
            let (eh, idx) = table[pos];
            if idx == u32::MAX {
                table[pos] = (h, unique.len() as u32);
                unique.push(item);
                break;
            }
            if eh == h {
                let g = &unique[idx as usize];
                let g_img = g.snapshot.image.as_ref().map(|im| im.sha256.as_str());
                let i_img = item.snapshot.image.as_ref().map(|im| im.sha256.as_str());
                if g.snapshot.kind == item.snapshot.kind
                    && !distinct_fav_categories(g, &item)
                    && !distinct_ticket_metadata(g, &item)
                    && g.field_key == item.field_key
                    && g_img == i_img
                    && g.snapshot.formats == item.snapshot.formats
                    && (std::sync::Arc::ptr_eq(&g.snapshot.text, &item.snapshot.text)
                        || g.snapshot.text == item.snapshot.text)
                    && g.snapshot.corrected == item.snapshot.corrected
                    && g.snapshot.field == item.snapshot.field
                    && same_app(&g.snapshot.app, &item.snapshot.app)
                {
                    let index = idx as usize;
                    if decorated(&item) && !decorated(&unique[index]) {
                        let previous = std::mem::replace(&mut unique[index], item);
                        combine(unique[index].to_mut(), previous.into_owned());
                    } else {
                        combine(unique[index].to_mut(), item.into_owned());
                    }
                    break;
                }
            }
            pos = (pos + 1) & mask;
        }
    }
    dedup_near_exact(&mut unique);

    // Finalize once, not after every piece of a long deletion.
    for group in &mut unique {
        let Cow::Owned(g) = group else { continue };
        if g.members.is_empty() {
            continue;
        }
        let mut ids = HashSet::new();
        g.members.retain(|m| ids.insert(m.snapshot.id.clone()));
        g.members
            .sort_by_key(|m| std::cmp::Reverse(m.snapshot.seen_at));
        let mut chains = HashSet::new();
        g.use_count = g
            .members
            .iter()
            .filter(|m| chains.insert(m.chain.as_str()))
            .fold(0u32, |total, m| total.saturating_add(m.use_count));
    }
    unique.sort_unstable_by(|a, b| {
        b.active_at()
            .cmp(&a.active_at())
            .then_with(|| b.snapshot.seen_at.cmp(&a.snapshot.seen_at))
            .then_with(|| a.snapshot.id.cmp(&b.snapshot.id))
    });
    unique
}

// A legacy input inserts the newer piece into the older text. Undoing a
// deletion does the reverse. Both use the exact contexts recorded by diff.
fn insertion_point(outer: &super::Snapshot, piece: &super::Snapshot) -> Option<usize> {
    if !outer.source_id.is_empty()
        && outer.source_id == piece.source_id
        && outer.source_start >= 0
        && piece.source_start >= 0
    {
        let start = outer.source_start as usize;
        let other = piece.source_start as usize;
        return if start + utf16_len(&outer.text) == other {
            Some(outer.text.len())
        } else if other + utf16_len(&piece.text) == start {
            Some(0)
        } else {
            None
        };
    }
    let (left, right) = (&piece.context_before, &piece.context_after);
    if left.is_empty() && right.is_empty() {
        return None;
    }
    let whole = format!(
        "{}{}{}",
        outer.context_before, outer.text, outer.context_after
    );
    let mut found = None;
    for offset in outer
        .text
        .grapheme_indices(true)
        .map(|(i, _)| i)
        .chain(Some(outer.text.len()))
    {
        if (offset == 0 || left.is_empty()) && (offset == outer.text.len() || right.is_empty()) {
            continue;
        }
        let pos = outer.context_before.len() + offset;
        if whole[..pos].ends_with(left)
            && whole[pos..].starts_with(right)
            && diff::context_before_at(&whole, pos) == *left
            && diff::context_after_at(&whole, pos) == *right
        {
            if found.is_some() {
                return None;
            }
            found = Some(offset);
        }
    }
    found
}

fn merge_draft_fragments(staged: &mut Vec<Cow<'_, Item>>, timeline: &[Item]) {
    const MAX_GAP: i64 = 300 * TICKS_PER_SEC;
    let mut by_field: HashMap<_, Vec<usize>> = HashMap::new();
    for (index, item) in staged.iter().enumerate() {
        if item.snapshot.image.is_none()
            && item.snapshot.formats.is_none()
            && !decorated(item)
            && !item.field_key.is_empty()
            && !item.pinned
            && !item.recovered
            && matches!(item.snapshot.kind, KIND_DELETION | KIND_INPUT)
            && !item.snapshot.text.is_empty()
        {
            by_field
                .entry(item.field_key.to_string())
                .or_default()
                .push(index);
        }
    }
    by_field.retain(|_, indices| indices.len() >= 2);
    if by_field.is_empty() {
        return;
    }
    // The full timeline includes recovered entries hidden from recommendations.
    let mut times: HashMap<_, Vec<i64>> = HashMap::new();
    for item in timeline {
        if by_field.contains_key(item.field_key.as_str()) {
            times
                .entry(item.field_key.as_str())
                .or_default()
                .push(item.snapshot.seen_at);
        }
    }
    let mut removed = vec![false; staged.len()];
    for (key, mut indices) in by_field {
        let Some(clock) = times.get_mut(key.as_str()) else {
            continue;
        };
        clock.sort_unstable();
        indices.sort_by_key(|&i| staged[i].snapshot.seen_at);
        let mut previous = None;
        for &idx in &indices {
            let Some(old) = previous.replace(idx) else {
                continue;
            };
            let (a, b) = (&staged[old].snapshot, &staged[idx].snapshot);
            let same_source = !a.source_id.is_empty()
                && a.source_id == b.source_id
                && a.source_start >= 0
                && b.source_start >= 0;
            let b_start = if b.created_at > 0 && b.created_at <= b.seen_at {
                b.created_at
            } else {
                b.seen_at
            };
            let no_intervening = if same_source {
                clock.partition_point(|&t| t <= b.seen_at)
                    - clock.partition_point(|&t| t < a.seen_at)
                    == 2
            } else {
                clock.partition_point(|&t| t <= a.seen_at)
                    >= clock.partition_point(|&t| t < b_start)
                    && clock.partition_point(|&t| t <= a.seen_at)
                        - clock.partition_point(|&t| t < a.seen_at)
                        == 1
            };
            if a.kind != b.kind
                || a.field != b.field
                || !same_app(&a.app, &b.app)
                || (!same_source
                    && (a.title != b.title
                        || b.seen_at <= a.seen_at
                        || b.seen_at.saturating_sub(a.seen_at) > MAX_GAP
                        || (b.created_at != 0 && b.created_at <= a.seen_at)))
                || !no_intervening
            {
                continue;
            }
            let (base, add) = if a.kind == KIND_INPUT {
                (old, idx)
            } else {
                (idx, old)
            };
            let (outer, piece) = (&staged[base].snapshot, &staged[add].snapshot);
            let Some(pos) = insertion_point(outer, piece) else {
                continue;
            };
            let mut text = String::with_capacity(outer.text.len() + piece.text.len());
            text.push_str(&outer.text[..pos]);
            text.push_str(&piece.text);
            text.push_str(&outer.text[pos..]);
            if a.kind == KIND_INPUT && super::revision::separate_drafts(&outer.text, &text) {
                continue;
            }
            let observed = a
                .input_observed_at
                .into_iter()
                .chain(b.input_observed_at)
                .min();
            let created = a.created_at;
            let source = if !a.source_id.is_empty() && a.source_id == b.source_id {
                (a.source_id.clone(), a.source_start.min(b.source_start))
            } else {
                (String::new(), -1)
            };
            let other = staged[add].to_mut();
            let other = std::mem::take(other);
            let target = staged[base].to_mut();
            combine(target, other);
            // The UI skips a member with the same ID as the parent. A synthetic
            // text has no original ID of its own, so leave all fragments reachable.
            if !target.snapshot.id.starts_with("merged:") {
                target.snapshot.id = format!("merged:{}", target.snapshot.id);
            }
            target.snapshot.text = text.into();
            target.snapshot.created_at = created;
            target.snapshot.input_observed_at = observed;
            (target.snapshot.source_id, target.snapshot.source_start) = source;
            removed[add] = true;
            previous = Some(base);
        }

        // A full clear of the same draft should offer one copy target. Keep
        // the input as an expandable member and keep the deletion timestamp.
        let mut prior = None;
        for idx in indices {
            if removed[idx] {
                continue;
            }
            let Some(old) = prior.replace(idx) else {
                continue;
            };
            let (a, b) = (&staged[old].snapshot, &staged[idx].snapshot);
            if a.kind == KIND_INPUT
                && b.kind == KIND_DELETION
                && a.text == b.text
                && same_app(&a.app, &b.app)
                && a.field == b.field
                && a.title == b.title
                && a.context_before == b.context_before
                && a.context_after == b.context_after
                && a.seen_at <= b.created_at
                && clock.partition_point(|&t| t <= a.seen_at)
                    >= clock.partition_point(|&t| t < b.created_at)
            {
                let input = staged[old].clone().into_owned();
                combine(staged[idx].to_mut(), input);
                removed[old] = true;
            }
        }
    }
    let mut keep = removed.into_iter();
    staged.retain(|_| !keep.next().unwrap());
}

/// 区分有原文位置的换行删除与富文本控件的空白占位。显示文字与复制原文分开。
pub fn deleted_line_break(s: &super::Snapshot) -> bool {
    s.kind == KIND_DELETION
        && !s.text.is_empty()
        && s.text.bytes().all(|c| matches!(c, b'\r' | b'\n'))
        && (!s.context_before.trim().is_empty() || !s.context_after.trim().is_empty())
}

/// Identifies unpinned blank editor placeholders (e.g. ProseMirror trailing `\n`) and historical
/// slider / read-only document media timer numeric noise so genuine user digits remain untouched.
pub fn is_display_noise(item: &Item) -> bool {
    if item.pinned
        || decorated(item)
        || item.snapshot.image.is_some()
        || matches!(item.snapshot.kind, KIND_CLIPBOARD | KIND_PROMPT | KIND_TYPO)
    {
        return false;
    }
    let s = &item.snapshot;
    if matches!(
        super::process_key(&s.app).as_str(),
        "global-undo" | "globalundo"
    ) {
        return true;
    }
    let trimmed = s.text.trim();
    if trimmed.is_empty() {
        return !deleted_line_break(s);
    }
    let is_timer_chars = |t: &str| {
        !t.is_empty()
            && t.chars()
                .all(|c| c.is_ascii_digit() || ".:/ %-+".contains(c))
    };
    let field_lower = s.field.trim();
    if (field_lower == "调整视频播放进度"
        || field_lower == "进度滑块"
        || field_lower == "视频音量"
        || field_lower.eq_ignore_ascii_case("seek")
        || field_lower.eq_ignore_ascii_case("volume"))
        && trimmed.chars().count() <= 24
        && is_timer_chars(trimmed)
    {
        return true;
    }
    // Read-only web root documents previously emitted 1-4 char diffs every second from live media
    // clocks ("0:17 / 3:19") or agent elapsed badges ("处理中 36秒").
    if trimmed.chars().count() <= 6
        && is_timer_chars(trimmed)
        && (!s.context_before.is_empty() || !s.context_after.is_empty())
    {
        let (b, a) = (s.context_before.as_str(), s.context_after.as_str());
        let media_slash_clock = (a.starts_with(" / ")
            && a[3..].chars().next().is_some_and(|c| c.is_ascii_digit()))
            || (b.contains(':') && a.contains(" / "))
            || (b.ends_with(" / ") && a.contains(':'));
        let elapsed_badge = (b.contains("处理中") || b.contains("用时"))
            && (a.starts_with('秒') || a.starts_with('s'));
        if media_slash_clock || elapsed_badge {
            return true;
        }
    }
    false
}

#[inline]
fn has_ascii_or_fullwidth_digit(s: &str) -> bool {
    s.chars()
        .any(|c| c.is_ascii_digit() || ('\u{ff10}'..='\u{ff19}').contains(&c))
}

#[inline]
fn is_raw_ime_pinyin(s: &str) -> bool {
    let t = s.trim();
    let len = t.len();
    if !(3..=32).contains(&len)
        || !t.contains('\'')
        || !t.bytes().all(|b| b.is_ascii_lowercase() || b == b'\'')
        || t.starts_with('\'')
        || t.ends_with('\'')
    {
        return false;
    }
    // Exclude common English contractions like "don't", "it's", "i'm", "we're", "you've", "he'll", "i'd".
    !matches!(
        t.rsplit_once('\'').map(|(_, suffix)| suffix),
        Some("s" | "t" | "m" | "d" | "re" | "ve" | "ll")
    )
}

#[inline]
fn has_cjk_char(s: &str) -> bool {
    s.encode_utf16().any(|c| {
        matches!(c, 0x4e00..=0x9fff | 0x3400..=0x4dbf | 0x3040..=0x30ff | 0xac00..=0xd7af | 0xf900..=0xfaff)
    })
}

fn mark_synthetic_id(item: &mut Item) {
    if !item.snapshot.id.starts_with("merged:") {
        item.snapshot.id = format!("merged:{}", item.snapshot.id);
    }
}

/// Reassembles same-timestamp fragments produced when a whole-field replacement shared 1-2 coincidental
/// characters (e.g. `"点击小"` + `"封"` + `"切歌的时候会跳"` + `"下别"`), using each piece's exact contexts.
fn try_reassemble_simultaneous_fragments(pieces: &[&super::Snapshot]) -> Option<String> {
    if pieces.len() < 2 {
        return None;
    }
    let mut ordered: Vec<&super::Snapshot> = pieces.to_vec();
    ordered.sort_by_key(|p| {
        (
            utf16_len(&p.context_before),
            std::cmp::Reverse(utf16_len(&p.context_after)),
        )
    });
    // First piece must anchor near the beginning (at most a 4-unit coincidental prefix).
    if utf16_len(&ordered[0].context_before) > 4 {
        return None;
    }
    let mut out = String::new();
    out.push_str(&ordered[0].context_before);
    out.push_str(&ordered[0].text);
    for idx in 1..ordered.len() {
        let prev = ordered[idx - 1];
        let cur = ordered[idx];
        // Find the short unchanged bridge (0..=4 units) between `prev` and `cur` verified by both contexts.
        let mut matched_bridge: Option<&str> = None;
        for (byte_end, _) in prev
            .context_after
            .char_indices()
            .take(6)
            .chain(Some((prev.context_after.len(), '\0')))
        {
            if byte_end > prev.context_after.len() || utf16_len(&prev.context_after[..byte_end]) > 4
            {
                break;
            }
            let bridge = &prev.context_after[..byte_end];
            let candidate_prefix_len = out.len() + bridge.len();
            let mut probe = String::with_capacity(candidate_prefix_len);
            probe.push_str(&out);
            probe.push_str(bridge);
            if probe.ends_with(&cur.context_before)
                && diff::context_before_at(&probe, probe.len()) == cur.context_before
                && prev.context_after[byte_end..].starts_with(cur.text.as_ref())
            {
                matched_bridge = Some(bridge);
                break;
            }
        }
        let bridge = matched_bridge?;
        out.push_str(bridge);
        out.push_str(&cur.text);
    }
    let last = ordered.last().unwrap();
    if utf16_len(&last.context_after) > 4 {
        return None;
    }
    out.push_str(&last.context_after);
    // Final cross-check: every piece must match its exact (context_before, text, context_after) inside `out`.
    let mut search_from = 0usize;
    for p in &ordered {
        let rel = out[search_from..].find(p.text.as_ref())?;
        let pos = search_from + rel;
        let end = pos + p.text.len();
        if diff::context_before_at(&out, pos) != p.context_before
            || diff::context_after_at(&out, end) != p.context_after
        {
            return None;
        }
        search_from = end;
    }
    Some(out)
}

fn find_unique_deletion_span(doc: &str, del: &super::Snapshot) -> Option<(usize, usize)> {
    let target = del.text.as_ref();
    if target.is_empty() || target.len() > doc.len() {
        return None;
    }
    let mut found = None;
    let mut start_at = 0usize;
    while let Some(rel) = doc[start_at..].find(target) {
        let pos = start_at + rel;
        let end = pos + target.len();
        if diff::context_before_at(doc, pos) == del.context_before
            && diff::context_after_at(doc, end) == del.context_after
        {
            if found.is_some() {
                return None;
            }
            found = Some((pos, end));
        }
        start_at = pos + target.chars().next().map_or(1, char::len_utf8);
    }
    found
}

fn find_unique_patch_insertion(
    doc: &str,
    ins: &super::Snapshot,
    relax_after_suffix: bool,
) -> Option<usize> {
    let (left, right) = (ins.context_before.as_str(), ins.context_after.as_str());
    if left.is_empty() && right.is_empty() {
        return None;
    }
    let mut found = None;
    for offset in doc
        .grapheme_indices(true)
        .map(|(i, _)| i)
        .chain(Some(doc.len()))
    {
        let left_ok = if left.is_empty() {
            offset == 0
        } else {
            doc[..offset].ends_with(left) && diff::context_before_at(doc, offset) == left
        };
        if !left_ok {
            continue;
        }
        let right_ok = if right.is_empty() {
            offset == doc.len()
        } else if relax_after_suffix {
            let rem = &doc[offset..];
            !rem.is_empty() && right.starts_with(rem)
        } else {
            doc[offset..].starts_with(right) && diff::context_after_at(doc, offset) == right
        };
        if right_ok {
            if found.is_some() {
                return None;
            }
            found = Some(offset);
        }
    }
    found
}

// A slow edit often arrives as a deletion and a complete new draft, rather than
// an insertion patch. Locate the removed words in the original, then require
// every untouched stretch to survive in order, allowing a continuation at the end.
fn full_draft_continues(
    before: &str,
    after: &str,
    deletions: &[usize],
    staged: &[Cow<'_, Item>],
) -> bool {
    if deletions.is_empty() {
        // Older histories may only have the two full snapshots. Keep the stricter
        // long-prefix rule in that case, also allowing an insertion in the middle.
        let (start, end, new_end) = diff::quick_utf8(before, after);
        if start == end {
            let added = &after[start..new_end];
            return !added.is_empty()
                && utf16_len(before) >= 6
                && !has_ascii_or_fullwidth_digit(added);
        }
        let tail = &before[start..];
        let n = utf16_len(tail);
        return utf16_len(&before[..start]) >= 6
            && n <= 8
            && utf16_len(&after[start..]) > n
            && !tail.contains(['\r', '\n'])
            && !has_ascii_or_fullwidth_digit(tail)
            && !has_ascii_or_fullwidth_digit(&after[start..]);
    }

    let mut spans = Vec::new();
    let mut deleted = 0;
    let mut cjk = false;
    for &i in deletions {
        let d = &staged[i].snapshot;
        deleted += utf16_len(&d.text);
        cjk |= has_cjk_char(&d.text);
        let max_deleted = if cjk { 8 } else { 16 };
        if deleted > max_deleted
            || d.text.contains(['\r', '\n'])
            || has_ascii_or_fullwidth_digit(&d.text)
        {
            return false;
        }
        let Some(span) = find_unique_deletion_span(before, d) else {
            return false;
        };
        spans.push(span);
    }
    let kept = utf16_len(before).saturating_sub(deleted);
    if kept < 2 || kept < deleted {
        return false;
    }
    spans.sort_unstable();
    let Some(mut rest) = after.strip_prefix(&before[..spans[0].0]) else {
        return false;
    };
    let max_infix = if cjk { 12 } else { 20 };
    for (i, &(_, end)) in spans.iter().enumerate() {
        let next = spans.get(i + 1).map_or(before.len(), |s| s.0);
        if next < end || (next == end && next != before.len()) {
            return false;
        }
        let unchanged = &before[end..next];
        let inserted = if unchanged.is_empty() {
            rest
        } else {
            let Some((inserted, remaining)) = rest.split_once(unchanged) else {
                return false;
            };
            if utf16_len(inserted) > max_infix {
                return false;
            }
            rest = remaining;
            inserted
        };
        if inserted.contains(['\r', '\n']) || has_ascii_or_fullwidth_digit(inserted) {
            return false;
        }
    }
    true
}

/// Stage-2 Synthesis & Correction Algorithm:
/// Runs after Stage-1 (`Session` real-time correction + strict adjacent `merge_draft_fragments`) to fold:
/// 1. Simultaneous shattered fragments from coincidental 1-2 char matches during whole-field replacements;
/// 2. Raw IME pinyin baselines/deletions (`ji'qing`) immediately superseded by CJK text in the same field;
/// 3. Full versions of a draft with matching local deletions, or a long shared stem;
/// 4. Cross-pause (>4s) or multi-edit contextual patches & continuations separated by minor non-numeric deletions
///    (e.g. `"剧情篇不要文字了"` -> delete `"文字"` + insert `"声音"` + append `"，"` -> `"剧情篇不要声音了，"`),
///    preserving every pre-edit draft and fragment inside expandable `members` and never merging across full clears.
fn second_stage_synthesize(staged: &mut Vec<Cow<'_, Item>>) {
    const SESSION_GAP: i64 = 900 * TICKS_PER_SEC;
    const SIMULTANEOUS_GAP: i64 = 25 * TICKS_PER_MS;
    let mut by_field: HashMap<String, Vec<usize>> = HashMap::new();
    for (idx, item) in staged.iter().enumerate() {
        if item.snapshot.image.is_none()
            && item.snapshot.formats.is_none()
            && !decorated(item)
            && !item.field_key.is_empty()
            && !item.pinned
            && !item.recovered
            && matches!(
                item.snapshot.kind,
                KIND_INPUT | KIND_DELETION | KIND_BASELINE
            )
            && !item.snapshot.text.is_empty()
        {
            by_field
                .entry(item.field_key.to_string())
                .or_default()
                .push(idx);
        }
    }
    by_field.retain(|_, list| list.len() >= 2);
    if by_field.is_empty() {
        return;
    }

    let mut removed = vec![false; staged.len()];

    for (_, mut indices) in by_field {
        indices.sort_by_key(|&i| {
            (
                staged[i].snapshot.seen_at,
                staged[i].snapshot.kind,
                &staged[i].snapshot.id,
            )
        });

        // Pass 2.1: Reassemble simultaneous shattered input (and paired deletion) fragments within 25ms.
        let mut cursor = 0usize;
        while cursor < indices.len() {
            let first_at = staged[indices[cursor]].snapshot.seen_at;
            let mut end = cursor + 1;
            while end < indices.len()
                && staged[indices[end]]
                    .snapshot
                    .seen_at
                    .saturating_sub(first_at)
                    <= SIMULTANEOUS_GAP
                && staged[indices[end]].snapshot.title == staged[indices[cursor]].snapshot.title
                && staged[indices[end]].snapshot.field == staged[indices[cursor]].snapshot.field
                && same_app(
                    &staged[indices[end]].snapshot.app,
                    &staged[indices[cursor]].snapshot.app,
                )
            {
                end += 1;
            }
            if end - cursor >= 2 {
                let batch = &indices[cursor..end];
                let in_idxs: Vec<usize> = batch
                    .iter()
                    .copied()
                    .filter(|&i| {
                        !removed[i]
                            && staged[i].snapshot.kind == KIND_INPUT
                            && (!staged[i].snapshot.context_before.is_empty()
                                || !staged[i].snapshot.context_after.is_empty())
                    })
                    .collect();
                let mut reassembled_input = false;
                if in_idxs.len() >= 2 {
                    let snaps: Vec<&super::Snapshot> =
                        in_idxs.iter().map(|&i| &*staged[i].snapshot).collect();
                    if let Some(full_in) = try_reassemble_simultaneous_fragments(&snaps) {
                        let keep_idx = *in_idxs.last().unwrap();
                        for &drop_i in &in_idxs[..in_idxs.len() - 1] {
                            let piece = std::mem::take(staged[drop_i].to_mut());
                            combine(staged[keep_idx].to_mut(), piece);
                            removed[drop_i] = true;
                        }
                        let target = staged[keep_idx].to_mut();
                        mark_synthetic_id(target);
                        target.snapshot.text = full_in.into();
                        target.snapshot.context_before.clear();
                        target.snapshot.context_after.clear();
                        reassembled_input = true;
                    }
                }
                // Only reassemble simultaneous deletions when paired with a simultaneous replacement input,
                // so pure multi-spot deletions (e.g. "约好明天上午出发" -> "约明天出发") stay separate.
                if reassembled_input {
                    let del_idxs: Vec<usize> = batch
                        .iter()
                        .copied()
                        .filter(|&i| {
                            !removed[i]
                                && staged[i].snapshot.kind == KIND_DELETION
                                && (!staged[i].snapshot.context_before.is_empty()
                                    || !staged[i].snapshot.context_after.is_empty())
                        })
                        .collect();
                    if del_idxs.len() >= 2 {
                        let snaps: Vec<&super::Snapshot> =
                            del_idxs.iter().map(|&i| &*staged[i].snapshot).collect();
                        if let Some(full_del) = try_reassemble_simultaneous_fragments(&snaps) {
                            let keep_idx = *del_idxs.last().unwrap();
                            for &drop_i in &del_idxs[..del_idxs.len() - 1] {
                                let piece = std::mem::take(staged[drop_i].to_mut());
                                combine(staged[keep_idx].to_mut(), piece);
                                removed[drop_i] = true;
                            }
                            let target = staged[keep_idx].to_mut();
                            mark_synthetic_id(target);
                            target.snapshot.text = full_del.into();
                            target.snapshot.context_before.clear();
                            target.snapshot.context_after.clear();
                        }
                    }
                }
            }
            cursor = end;
        }

        // Pass 2.2: Raw IME pinyin -> CJK folding, prefix draft evolution, and contextual edit-replay synthesis.
        let live: Vec<usize> = indices.into_iter().filter(|&i| !removed[i]).collect();
        let mut active_base: Option<usize> = None;
        let mut pending_dels: Vec<usize> = Vec::new();
        let mut pending_pinyin: Vec<usize> = Vec::new();

        let mut pos = 0usize;
        let mut frame_end = 0;
        while pos < live.len() {
            // 同一毫秒有多份独立全文时，时间和随机版本标识都无法证明续写方向。
            // 在挑选旧稿之前整体隔离这一帧。一个删除和唯一一份新稿仍可回放。
            if pos >= frame_end {
                let frame = staged[live[pos]].snapshot.seen_at.div_euclid(TICKS_PER_MS);
                frame_end = pos + 1;
                while frame_end < live.len()
                    && staged[live[frame_end]]
                        .snapshot
                        .seen_at
                        .div_euclid(TICKS_PER_MS)
                        == frame
                {
                    frame_end += 1;
                }
                if frame_end > pos + 1
                    && live[pos..frame_end]
                        .iter()
                        .filter(|&&i| {
                            let s = &staged[i].snapshot;
                            s.kind == KIND_INPUT
                                && s.context_before.is_empty()
                                && s.context_after.is_empty()
                        })
                        .nth(1)
                        .is_some()
                {
                    active_base = None;
                    pending_dels.clear();
                    pending_pinyin.clear();
                    pos = frame_end;
                    continue;
                }
            }
            let idx = live[pos];
            if removed[idx] {
                pos += 1;
                continue;
            }
            let kind = staged[idx].snapshot.kind;
            let seen_at = staged[idx].snapshot.seen_at;

            if let Some(base_i) = active_base {
                let base_s = &staged[base_i].snapshot;
                if seen_at.saturating_sub(base_s.seen_at) > SESSION_GAP
                    || staged[idx].snapshot.title != base_s.title
                    || staged[idx].snapshot.field != base_s.field
                    || !same_app(&staged[idx].snapshot.app, &base_s.app)
                {
                    active_base = None;
                    pending_dels.clear();
                    pending_pinyin.clear();
                }
            }

            if kind == KIND_BASELINE {
                if is_raw_ime_pinyin(&staged[idx].snapshot.text) {
                    pending_pinyin.push(idx);
                } else if let Some(base_i) = active_base.filter(|&i| {
                    let base = &staged[i].snapshot;
                    base.context_before.is_empty()
                        && base.context_after.is_empty()
                        && base.text == staged[idx].snapshot.text
                        && is_near_time(&staged[i], &staged[idx])
                }) {
                    // Keep a repeated read on the same ticket when returning to
                    // the field. After replay its text will no longer be identical.
                    let reread = std::mem::take(staged[idx].to_mut());
                    combine(staged[base_i].to_mut(), reread);
                    removed[idx] = true;
                } else {
                    // After returning to an existing field the first snapshot is
                    // the original document. Later edits can be tiny patches.
                    active_base = Some(idx);
                    pending_dels.clear();
                    pending_pinyin.clear();
                }
                pos += 1;
                continue;
            }

            // A final input may already be paired with its clear by
            // merge_draft_fragments. Finish that draft before closing the field.
            let current = &staged[idx];
            let full = current.snapshot.context_before.is_empty()
                && current.snapshot.context_after.is_empty();
            if full
                && (kind == KIND_INPUT
                    || current.members.iter().any(|m| {
                        m.snapshot.kind == KIND_INPUT && m.snapshot.text == current.snapshot.text
                    }))
            {
                if let Some(base_i) = active_base {
                    let base = &staged[base_i].snapshot;
                    if base.context_before.is_empty()
                        && base.context_after.is_empty()
                        && (base.kind == KIND_INPUT || !pending_dels.is_empty())
                        && full_draft_continues(
                            &base.text,
                            &current.snapshot.text,
                            &pending_dels,
                            staged,
                        )
                        && !super::revision::separate_drafts(&base.text, &current.snapshot.text)
                    {
                        for old in pending_dels.drain(..).chain(Some(base_i)) {
                            let original = std::mem::take(staged[old].to_mut());
                            combine(staged[idx].to_mut(), original);
                            removed[old] = true;
                        }
                        active_base = None;
                    }
                }
            }

            if kind == KIND_DELETION {
                if full {
                    if is_raw_ime_pinyin(&staged[idx].snapshot.text) {
                        pending_pinyin.push(idx);
                    } else {
                        // A full-field clear marks a sent/cleared message boundary: close the current draft!
                        if let Some(base_i) = active_base.take() {
                            if staged[base_i].snapshot.text == staged[idx].snapshot.text
                                && staged[base_i].snapshot.context_before.is_empty()
                                && staged[base_i].snapshot.context_after.is_empty()
                            {
                                let base_item = std::mem::take(staged[base_i].to_mut());
                                combine(staged[idx].to_mut(), base_item);
                                removed[base_i] = true;
                            }
                        }
                        pending_dels.clear();
                        pending_pinyin.clear();
                    }
                } else if active_base.is_some() {
                    pending_dels.push(idx);
                }
                pos += 1;
                continue;
            }

            // `kind == KIND_INPUT`
            // Fold preceding raw IME pinyin baseline/deletion only when directly overwritten in the same replacement
            // observation by CJK text at field start (never across an independent message clear).
            if !pending_pinyin.is_empty()
                && staged[idx].snapshot.context_before.is_empty()
                && has_cjk_char(&staged[idx].snapshot.text)
            {
                let replaced_same_frame = pending_pinyin.iter().any(|&py_i| {
                    staged[py_i].snapshot.kind == KIND_DELETION
                        && seen_at.saturating_sub(staged[py_i].snapshot.seen_at) <= SIMULTANEOUS_GAP
                });
                if replaced_same_frame {
                    for py_i in pending_pinyin.drain(..) {
                        if seen_at.saturating_sub(staged[py_i].snapshot.seen_at)
                            <= 60 * TICKS_PER_SEC
                        {
                            let py_item = std::mem::take(staged[py_i].to_mut());
                            combine(staged[idx].to_mut(), py_item);
                            removed[py_i] = true;
                        }
                    }
                } else {
                    pending_pinyin.clear();
                }
            } else {
                pending_pinyin.clear();
            }

            if full {
                active_base = Some(idx);
                pending_dels.clear();
                pos += 1;
                continue;
            }

            // Collect simultaneous `KIND_INPUT` patches at the same timestamp (within 25ms) so multi-edit
            // corrections like `[insert "声音", append "，"]` are replayed together against `active_base`.
            let mut patch_group = vec![idx];
            let mut look = pos + 1;
            while look < live.len() {
                let next_i = live[look];
                if removed[next_i] {
                    look += 1;
                    continue;
                }
                let ns = &staged[next_i].snapshot;
                if ns.seen_at.saturating_sub(seen_at) > SIMULTANEOUS_GAP
                    || ns.title != staged[idx].snapshot.title
                    || ns.field != staged[idx].snapshot.field
                    || !same_app(&ns.app, &staged[idx].snapshot.app)
                {
                    break;
                }
                if ns.kind == KIND_DELETION
                    && (!ns.context_before.is_empty() || !ns.context_after.is_empty())
                    && active_base.is_some()
                {
                    pending_dels.push(next_i);
                    look += 1;
                } else if ns.kind == KIND_INPUT
                    && (!ns.context_before.is_empty() || !ns.context_after.is_empty())
                {
                    patch_group.push(next_i);
                    look += 1;
                } else {
                    break;
                }
            }

            let mut merged_into_base = false;
            if let Some(base_i) = active_base {
                let orig_text = staged[base_i].snapshot.text.as_ref();
                let orig_units = utf16_len(orig_text);
                let mut working = orig_text.to_owned();
                let mut dels_valid = true;

                for &d_i in &pending_dels {
                    let ds = &staged[d_i].snapshot;
                    let d_units = utf16_len(&ds.text);
                    let max_del = if has_cjk_char(&ds.text) { 8 } else { 16 };
                    // Respect safety boundary: never swallow numeric edits, multiline deletions, or major rewrites.
                    if has_ascii_or_fullwidth_digit(&ds.text)
                        || ds.text.contains('\n')
                        || ds.text.contains('\r')
                        || d_units > max_del
                        || orig_units.saturating_sub(d_units) < 2
                        || d_units > orig_units.saturating_sub(d_units) + 2
                    {
                        dels_valid = false;
                        break;
                    }
                    if let Some((s_byte, e_byte)) = find_unique_deletion_span(&working, ds) {
                        working.replace_range(s_byte..e_byte, "");
                    } else {
                        dels_valid = false;
                        break;
                    }
                }

                if dels_valid {
                    // Sort simultaneous patches left-to-right by `context_before` length so earlier edits apply first.
                    let mut ordered_patches = patch_group.clone();
                    if ordered_patches.len() > 1 {
                        ordered_patches
                            .sort_by_key(|&pi| utf16_len(&staged[pi].snapshot.context_before));
                    }
                    let multi = ordered_patches.len() > 1;
                    let mut patches_ok = true;
                    for (p_pos, &p_i) in ordered_patches.iter().enumerate() {
                        let ps = &staged[p_i].snapshot;
                        if !pending_dels.is_empty() && has_ascii_or_fullwidth_digit(&ps.text) {
                            patches_ok = false;
                            break;
                        }
                        let relax_after = multi && p_pos + 1 < ordered_patches.len();
                        if let Some(ins_byte) =
                            find_unique_patch_insertion(&working, ps, relax_after)
                        {
                            working.insert_str(ins_byte, &ps.text);
                        } else {
                            patches_ok = false;
                            break;
                        }
                    }
                    // Verify the final patch's contexts hold on the completed `working` string.
                    if patches_ok && multi {
                        let last_p = &staged[*ordered_patches.last().unwrap()].snapshot;
                        if !last_p.context_after.is_empty()
                            && !working.ends_with(&last_p.context_after)
                            && !working.contains(last_p.text.as_ref())
                        {
                            patches_ok = false;
                        }
                    }
                    if patches_ok
                        && working != orig_text
                        && !super::revision::separate_drafts(orig_text, &working)
                    {
                        let observed = ordered_patches
                            .iter()
                            .filter_map(|&pi| staged[pi].snapshot.input_observed_at)
                            .min();
                        for i in pending_dels.drain(..).chain(ordered_patches) {
                            let piece = std::mem::take(staged[i].to_mut());
                            combine(staged[base_i].to_mut(), piece);
                            removed[i] = true;
                        }
                        let target = staged[base_i].to_mut();
                        mark_synthetic_id(target);
                        target.snapshot.kind = KIND_INPUT;
                        target.snapshot.text = working.into();
                        target.snapshot.input_observed_at =
                            target.snapshot.input_observed_at.or(observed);
                        merged_into_base = true;
                    }
                }
            }
            if !merged_into_base {
                pending_dels.clear();
                active_base = Some(*patch_group.last().unwrap());
            }
            pos = look;
        }
    }

    let mut keep = removed.into_iter();
    staged.retain(|_| !keep.next().unwrap());
}

pub fn group(raw: &[Item]) -> Vec<Item> {
    group_records(raw, false)
}

pub(crate) fn group_records(raw: &[Item], day_group: bool) -> Vec<Item> {
    let refs: Vec<&Item> = raw.iter().collect();
    group_cow(&refs, raw, day_group)
        .into_iter()
        .map(Cow::into_owned)
        .collect()
}

pub fn group_preserving_seen_at(raw: &[Item]) -> Vec<Item> {
    let mut out = group(raw);
    out.sort_unstable_by(|a, b| {
        b.snapshot
            .seen_at
            .cmp(&a.snapshot.seen_at)
            .then_with(|| a.snapshot.id.cmp(&b.snapshot.id))
    });
    out
}

pub fn group_favorites(items: Vec<Item>) -> Vec<Item> {
    group_preserving_seen_at(&items)
}

pub fn recommendations(raw: &[Item], now: i64) -> Vec<Rank> {
    let max_seen = now + 600 * TICKS_PER_SEC;
    let candidates: Vec<&Item> = raw
        .iter()
        .filter(|i| {
            i.snapshot.seen_at <= max_seen
                && i.snapshot.kind != KIND_TYPO
                && !(i.snapshot.kind == KIND_DELETION && i.recovered)
        })
        .collect();
    if candidates.is_empty() {
        return Vec::new();
    }
    let grouped = group_cow(&candidates, raw, false);
    let recent_cutoff = now - 3600 * TICKS_PER_SEC;
    grouped
        .into_iter()
        .map(|item| {
            let seen_at = item.snapshot.seen_at;
            let active_at = item.active_at();
            let recent_input = item
                .snapshot
                .input_observed_at
                .is_some_and(|at| at <= seen_at && at >= recent_cutoff);
            let reason = match item.snapshot.kind {
                KIND_CLIPBOARD => "剪贴板",
                KIND_DELETION => "删除",
                KIND_INPUT => "输入",
                KIND_PROMPT => "收藏",
                _ => "正文",
            };
            Rank {
                item: item.into_owned(),
                weight: active_at as f64,
                recent_input,
                reason,
            }
        })
        .collect()
}

pub fn local(ticks: i64) -> chrono::DateTime<chrono::Local> {
    chrono::DateTime::from_timestamp_millis(super::Ticks(ticks).to_unix_millis())
        .unwrap_or_default()
        .with_timezone(&chrono::Local)
}

pub fn period(at: i64, now: i64) -> String {
    let date = local(at).date_naive();
    match (local(now).date_naive() - date).num_days() {
        0 => "今天".to_owned(),
        1 => "昨天".to_owned(),
        _ => date.format("%Y-%m-%d").to_string(),
    }
}

#[derive(Clone, Debug, Default)]
pub struct TypoSummary {
    pub total: usize,
    pub app_count: usize,
    pub apps_line: String,
    pub pairs_line: String,
    pub tooltip: String,
    pub pair_counts: HashMap<(String, String), u32>,
}

pub fn summarize_typos<'a>(items: impl IntoIterator<Item = &'a Item>) -> TypoSummary {
    let mut total = 0usize;
    let mut by_app: HashMap<String, (String, u32)> = HashMap::new();
    let mut pair_counts: HashMap<(String, String), u32> = HashMap::new();
    for item in items {
        let s = &item.snapshot;
        if s.kind != KIND_TYPO {
            continue;
        }
        total += 1;
        let app_key = super::process_key(&s.app);
        by_app
            .entry(app_key)
            .or_insert_with(|| (s.app.clone(), 0))
            .1 += 1;
        let pair = typo_display_pair(&s.text, &s.corrected, &s.context_before, &s.context_after);
        *pair_counts.entry(pair).or_insert(0) += 1;
    }
    if total == 0 {
        return TypoSummary::default();
    }
    let mut apps: Vec<(String, u32)> = by_app.into_values().collect();
    apps.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let mut pairs: Vec<((String, String), u32)> =
        pair_counts.iter().map(|(k, &v)| (k.clone(), v)).collect();
    pairs.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    let apps_top: Vec<String> = apps
        .iter()
        .take(3)
        .map(|(app, n)| format!("{app} {n}次"))
        .collect();
    let pairs_top: Vec<String> = pairs
        .iter()
        .take(4)
        .map(|((w, c), n)| format!("{w}→{c} ×{n}"))
        .collect();
    let apps_full: Vec<String> = apps
        .iter()
        .take(8)
        .map(|(app, n)| format!("{app} {n} 次"))
        .collect();
    let pairs_full: Vec<String> = pairs
        .iter()
        .take(10)
        .map(|((w, c), n)| format!("{w} → {c}（{n} 次）"))
        .collect();
    let tooltip = format!(
        "常错应用：{}\n高频改错：{}",
        apps_full.join(" · "),
        pairs_full.join("、")
    );
    TypoSummary {
        total,
        app_count: apps.len(),
        apps_line: format!("常错应用：{}", apps_top.join(" · ")),
        pairs_line: format!("高频改错：{}", pairs_top.join(" · ")),
        tooltip,
        pair_counts,
    }
}
