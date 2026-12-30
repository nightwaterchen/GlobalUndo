//! 仅供分组视图使用。只计算展示关联，不写回事件、版本或来源链。
use crate::core::{self, Item, Snapshot, KIND_BASELINE, KIND_DELETION, KIND_INPUT, TICKS_PER_SEC};
use std::collections::HashMap;
use unicode_segmentation::UnicodeSegmentation;

const NORMAL: i64 = 900 * TICKS_PER_SEC;
const LIMIT: i64 = 3600 * TICKS_PER_SEC;

#[derive(Debug)]
pub struct Stack {
    pub head: usize,
    pub indices: Vec<usize>,
    pub text: String,
}

fn boundary(i: &Item) -> bool {
    let s = &i.snapshot;
    i.pinned
        || i.recovered
        || i.field_key.is_empty()
        || s.sticky_at > 0
        || !s.label.is_empty()
        || s.image.is_some()
        || s.formats.is_some()
        || !matches!(s.kind, KIND_INPUT | KIND_BASELINE | KIND_DELETION)
}

fn full(s: &Snapshot) -> bool {
    s.context_before.is_empty() && s.context_after.is_empty()
}

fn sensitive(s: &str) -> bool {
    s.chars()
        .any(|c| c.is_numeric() || matches!(c, '\n' | '\r'))
}

fn changed_numerals(old: &str, new: &str) -> bool {
    // is_numeric 不覆盖常见汉字数码。只比较改动范围的数码，保留“一起→一同”。
    let numeral = |c: &char| {
        "零〇一二三四五六七八九十百千万亿两壹贰叁肆伍陆柒捌玖拾佰仟萬億貳參陸兩".contains(*c)
    };
    !old.chars().filter(numeral).eq(new.chars().filter(numeral))
}

// 同一输入框的连续长稿。部分应用反复上报同一位置的整段输入，须同时核对两侧上下文。
fn consecutive_drafts(prior: &Snapshot, deletion: Option<&Snapshot>, next: &Snapshot) -> bool {
    if prior.kind != KIND_INPUT
        || next.kind != KIND_INPUT
        || prior.title != next.title
        || prior.context_before != next.context_before
        || prior.context_after != next.context_after
        || !(1..=60 * TICKS_PER_SEC).contains(&next.seen_at.saturating_sub(prior.seen_at))
    {
        return false;
    }
    let (start, a, b) = core::diff::quick_utf8(&prior.text, &next.text);
    let (left, old, new, right) = (
        &prior.text[..start],
        &prior.text[start..a],
        &next.text[start..b],
        &prior.text[a..],
    );
    let changed = old.chars().count().max(new.chars().count());
    if (old.trim().is_empty() && new.trim().is_empty())
        || changed > 24
        || sensitive(old)
        || sensitive(new)
        || changed_numerals(old, new)
        || core::revision::separate_edit(left, old, new, right)
    {
        return false;
    }
    let shared = left
        .chars()
        .chain(right.chars())
        .filter(|c| !c.is_whitespace())
        .count();
    if shared < 32 || changed * 4 > shared {
        return false;
    }
    if let Some(d) = deletion {
        // 有删除记录时不能只看两稿相似。删掉的原文与唯一位置都必须对上。
        if d.seen_at <= prior.seen_at
            || d.title != prior.title
            || old.is_empty()
            || d.text.as_ref() != old
        {
            return false;
        }
        let doc = format!(
            "{}{}{}",
            prior.context_before, prior.text, prior.context_after
        );
        let offset = prior.context_before.len();
        return location(&doc, d, old) == Some((offset + start, offset + a));
    }
    true
}

// 和原程序一样，左右各取本行最多 24 个 UTF-16 单元；只允许完整字形边界。
// 找到两个相符的位置就放弃，不把第一个命中当作唯一定位。
fn location(doc: &str, patch: &Snapshot, removed: &str) -> Option<(usize, usize)> {
    if full(patch) {
        return None;
    }
    let mut found = None;
    let units = core::units(doc);
    let mut offset = 0;
    let removed_units = core::utf16_len(removed);
    for (start, g) in doc.grapheme_indices(true).chain(Some((doc.len(), ""))) {
        let end = start + removed.len();
        if doc[start..].starts_with(removed)
            && doc[..start].ends_with(&patch.context_before)
            && doc[end..].starts_with(&patch.context_after)
            && core::diff::context_before(&units, offset) == patch.context_before
            && core::diff::context_after(&units, offset + removed_units) == patch.context_after
            && (removed.is_empty()
                || end == doc.len()
                || doc[start..]
                    .grapheme_indices(true)
                    .any(|(j, _)| start + j == end))
        {
            if found.is_some() {
                return None;
            }
            found = Some((start, end));
        }
        offset += core::utf16_len(g);
    }
    found
}

// 只接受能用一处有证据的局部编辑解释的转移。后续折叠使用已经还原的全文。
fn replay(
    doc: &str,
    prior: &Snapshot,
    deletion: Option<&Snapshot>,
    next: &Snapshot,
) -> Option<String> {
    let gap = next.seen_at.checked_sub(prior.seen_at)?;
    if !(1..=LIMIT).contains(&gap) {
        return None;
    }
    let strict = gap > NORMAL || prior.title != next.title;
    let (start, end) = if let Some(d) = deletion {
        if d.seen_at <= prior.seen_at
            || (d.title != prior.title && d.title != next.title)
            || d.text.is_empty()
            || sensitive(&d.text)
            || core::utf16_len(&d.text) > 8
        {
            return None;
        }
        location(doc, d, &d.text)?
    } else {
        // 没有删除证据时不把两份相似的全文猜作同稿。
        location(doc, next, "")?
    };
    let (left, right) = (&doc[..start], &doc[end..]);
    let remaining = core::utf16_len(left) + core::utf16_len(right);
    if remaining < if strict { 6 } else { 3 } || remaining < core::utf16_len(&doc[start..end]) {
        return None;
    }
    let replacement = if full(next) {
        next.text.strip_prefix(left)?.strip_suffix(right)?
    } else {
        // 删除和补字必须指向同一个空隙。
        if let Some(d) = deletion {
            if d.context_before != next.context_before || d.context_after != next.context_after {
                return None;
            }
        }
        next.text.as_ref()
    };
    if replacement.is_empty()
        || sensitive(replacement)
        || changed_numerals(&doc[start..end], replacement)
        || replacement == &doc[start..end]
        || (deletion.is_some() && core::utf16_len(replacement) > 12)
    {
        return None;
    }
    let edited = format!("{left}{replacement}{right}");
    (!core::revision::separate_drafts(doc, &edited)).then_some(edited)
}

pub fn fold<'a>(timeline: impl IntoIterator<Item = &'a Item>, rows: &[&Item]) -> Vec<Stack> {
    let mut stacks: Vec<_> = rows
        .iter()
        .enumerate()
        .map(|(i, r)| {
            Some(Stack {
                head: i,
                indices: vec![i],
                text: r.snapshot.text.to_string(),
            })
        })
        .collect();
    let mut fields: HashMap<&str, Vec<usize>> = HashMap::new();
    for (i, r) in rows.iter().enumerate() {
        if !r.field_key.is_empty() {
            fields.entry(r.field_key.as_str()).or_default().push(i);
        }
    }
    // 已恢复或已置顶的记录仍可以阻断前后两份草稿。
    let mut breaks: HashMap<&str, Vec<i64>> = HashMap::new();
    for r in timeline {
        if boundary(r) || (r.snapshot.kind == KIND_DELETION && full(&r.snapshot)) {
            breaks
                .entry(r.field_key.as_str())
                .or_default()
                .push(r.snapshot.seen_at);
        }
    }
    for times in breaks.values_mut() {
        times.sort_unstable();
    }
    for (field, mut indices) in fields {
        if indices.len() < 2 {
            continue;
        }
        indices.sort_unstable_by_key(|&i| {
            let s = &rows[i].snapshot;
            (s.seen_at, s.kind, &s.id)
        });
        let mut open: Vec<usize> = vec![];
        let mut pending: Option<usize> = None;
        let mut prior_draft: Option<usize> = None;
        for (pos, &i) in indices.iter().enumerate() {
            let item = rows[i];
            let s = &item.snapshot;
            let prior = prior_draft.take();
            let interrupted = pos.checked_sub(1).is_some_and(|p| {
                let old = &rows[indices[p]].snapshot;
                old.field != s.field
                    || core::process_key(&old.app) != core::process_key(&s.app)
                    || breaks.get(field).is_some_and(|times| {
                        let at = times.partition_point(|&t| t <= old.seen_at);
                        times.get(at).is_some_and(|&t| t < s.seen_at)
                    })
            });
            if interrupted {
                open.clear();
                pending = None;
            }
            if boundary(item)
                || item.members.iter().any(|m| {
                    boundary(m)
                        || m.field_key != item.field_key
                        || m.snapshot.field != s.field
                        || core::process_key(&m.snapshot.app) != core::process_key(&s.app)
                })
            {
                open.clear();
                pending = None;
                continue;
            }
            let clear = s.kind == KIND_DELETION && full(s);
            let paired = clear
                && item
                    .members
                    .iter()
                    .any(|m| m.snapshot.kind == KIND_INPUT && m.snapshot.text == s.text);
            if clear && !paired {
                open.clear();
                pending = None;
                continue;
            }
            if s.kind == KIND_DELETION && !clear {
                if pending.is_some() {
                    open.clear();
                } else if !interrupted {
                    prior_draft = prior;
                }
                pending = Some(i);
                continue;
            }
            let deletion = pending.take();
            let simultaneous = |j: usize| {
                rows[j].snapshot.seen_at.div_euclid(core::TICKS_PER_MS)
                    == s.seen_at.div_euclid(core::TICKS_PER_MS)
                    && Some(j) != deletion
            };
            if pos.checked_sub(1).is_some_and(|p| simultaneous(indices[p]))
                || indices.get(pos + 1).is_some_and(|&j| simultaneous(j))
            {
                open.clear();
                continue;
            }
            open.retain(|&old| s.seen_at.saturating_sub(rows[old].snapshot.seen_at) <= LIMIT);
            let mut matches = open.iter().filter_map(|&old| {
                let text = replay(
                    &stacks[old].as_ref()?.text,
                    &rows[old].snapshot,
                    deletion.map(|d| &*rows[d].snapshot),
                    s,
                )?;
                Some((old, text))
            });
            let replayed = matches.next();
            let ambiguous = matches.next().is_some();
            let unlocated = !full(s) && replayed.is_none();
            // 没有可重放的补字时，再核对紧邻的长稿。未定位的片段不能作为下次拼接的全文。
            let candidate = replayed.or_else(|| {
                let old = prior?;
                (!interrupted
                    && stacks[old].as_ref()?.text == rows[old].snapshot.text.as_ref()
                    && consecutive_drafts(
                        &rows[old].snapshot,
                        deletion.map(|d| &*rows[d].snapshot),
                        s,
                    ))
                .then(|| (old, s.text.to_string()))
            });
            if !ambiguous && s.kind == KIND_INPUT {
                prior_draft = Some(i);
            }
            if let Some((old, text)) = candidate.filter(|_| !ambiguous) {
                let mut stack = stacks[old].take().unwrap();
                stack.head = i;
                stack.text = text;
                if let Some(d) = deletion {
                    stack.indices.push(d);
                    stacks[d] = None;
                }
                stack.indices.push(i);
                stacks[i] = Some(stack);
                open.retain(|&j| j != old);
            }
            if clear || unlocated || ambiguous {
                open.clear();
                continue;
            }
            // 相同标题的新全文替代旧候选；短暂切去另一个标题可保留少量备选。
            open.retain(|&j| rows[j].snapshot.title != s.title);
            if open.len() == 4 {
                open.remove(0);
            }
            open.push(i);
        }
    }
    let mut result: Vec<_> = stacks.into_iter().flatten().collect();
    for stack in &mut result {
        stack.indices.sort_unstable();
    }
    result.sort_unstable_by_key(|s| s.indices[0]);
    result
}
