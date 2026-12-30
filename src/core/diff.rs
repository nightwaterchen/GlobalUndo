use super::{text, utf16_len};
use unicode_segmentation::{GraphemeCursor, UnicodeSegmentation};

#[derive(Clone, Debug)]
pub struct Edit {
    pub start: usize,
    pub new_start: usize,
    pub deleted: Vec<u16>,
    pub inserted: Vec<u16>,
    pub ambiguous: bool,
}

impl Edit {
    pub fn end(&self) -> usize {
        self.start + self.deleted.len()
    }
    pub fn new_end(&self) -> usize {
        self.new_start + self.inserted.len()
    }
}

#[derive(Default, Debug)]
pub struct Diff {
    pub exact: bool,
    pub coarse: bool,
    pub edits: Vec<Edit>,
}

pub struct SpanDiff {
    pub diff: Diff,
    pub unchanged: bool,
    pub head: usize,
    pub tail: usize,
    pub win_start: usize,
    pub win_offset_units: usize,
    pub prev_units: usize,
    pub next_units: usize,
}

#[inline]
fn utf16_len_bytes(bytes: &[u8]) -> usize {
    let mut n = 0usize;
    for &b in bytes {
        n += ((b & 0xc0 != 0x80) as usize) + ((b >= 0xf0) as usize);
    }
    n
}

#[inline]
fn common_prefix_and_units(a: &[u8], b: &[u8]) -> (usize, usize, usize) {
    let (mut n, mut u16_n) = (0usize, 0usize);
    for (ca, cb) in a
        .as_chunks::<64>()
        .0
        .iter()
        .zip(b.as_chunks::<64>().0.iter())
    {
        let (mut diff, mut high) = (0u64, 0u64);
        for i in (0..64).step_by(8) {
            let wa = u64::from_ne_bytes(ca[i..i + 8].try_into().unwrap());
            let wb = u64::from_ne_bytes(cb[i..i + 8].try_into().unwrap());
            diff |= wa ^ wb;
            high |= wa;
        }
        if diff != 0 {
            break;
        }
        if (high & 0x8080_8080_8080_8080) == 0 {
            u16_n += 64;
        } else {
            u16_n += utf16_len_bytes(ca);
        }
        n += 64;
    }
    let rem = a[n..]
        .iter()
        .zip(&b[n..])
        .take_while(|(x, y)| x == y)
        .count();
    (n + rem, n, u16_n)
}

#[inline]
pub(crate) fn common_prefix_bytes(a: &[u8], b: &[u8]) -> usize {
    let mut n = 0;
    for (ca, cb) in a
        .as_chunks::<64>()
        .0
        .iter()
        .zip(b.as_chunks::<64>().0.iter())
    {
        if ca != cb {
            break;
        }
        n += 64;
    }
    n + a[n..]
        .iter()
        .zip(&b[n..])
        .take_while(|(x, y)| x == y)
        .count()
}

#[inline]
pub(crate) fn common_suffix_bytes(a: &[u8], b: &[u8]) -> usize {
    let mut n = 0;
    for (ca, cb) in a.rchunks_exact(64).zip(b.rchunks_exact(64)) {
        if ca != cb {
            break;
        }
        n += 64;
    }
    n + a[..a.len() - n]
        .iter()
        .rev()
        .zip(b[..b.len() - n].iter().rev())
        .take_while(|(x, y)| x == y)
        .count()
}

#[inline]
fn is_boundary(s: &str, at: usize) -> bool {
    if at == 0 || at == s.len() {
        return true;
    }
    let bytes = s.as_bytes();
    if (0x20..=0x7e).contains(&bytes[at - 1]) && (0x20..=0x7e).contains(&bytes[at]) {
        return true;
    }
    GraphemeCursor::new(at, s.len(), true)
        .is_boundary(s, 0)
        .unwrap()
}

fn prev_boundary(s: &str, pos: usize) -> usize {
    if is_boundary(s, pos) {
        pos
    } else {
        GraphemeCursor::new(pos, s.len(), true)
            .prev_boundary(s, 0)
            .unwrap()
            .unwrap_or(0)
    }
}

fn step_prev_grapheme(s: &str, pos: usize) -> usize {
    if pos == 0 {
        return 0;
    }
    let bytes = s.as_bytes();
    if pos >= 2
        && (0x20..=0x7e).contains(&bytes[pos - 1])
        && (0x20..=0x7e).contains(&bytes[pos - 2])
    {
        return pos - 1;
    }
    GraphemeCursor::new(pos, s.len(), true)
        .prev_boundary(s, 0)
        .unwrap()
        .unwrap_or(0)
}

fn common_graphemes_fused(a: &str, b: &str) -> (usize, usize, usize, usize) {
    let (ab, bb) = (a.as_bytes(), b.as_bytes());
    let (mut head, counted, u16_counted) = common_prefix_and_units(ab, bb);
    if head == ab.len() && ab.len() == bb.len() {
        let total = u16_counted + utf16_len_bytes(&ab[counted..]);
        return (head, 0, ab.len(), total);
    }
    while !a.is_char_boundary(head) || !b.is_char_boundary(head) {
        head -= 1;
    }
    head = prev_boundary(a, head).min(prev_boundary(b, head));
    let mut tail = common_suffix_bytes(&ab[head..], &bb[head..]);
    while !a.is_char_boundary(a.len() - tail) || !b.is_char_boundary(b.len() - tail) {
        tail -= 1;
    }
    for _ in 0..64 {
        if tail == 0 || (is_boundary(a, a.len() - tail) && is_boundary(b, b.len() - tail)) {
            return (head, tail, counted, u16_counted);
        }
        tail -= a[a.len() - tail..].chars().next().unwrap().len_utf8();
    }
    let (ra, rb) = (&a[head..], &b[head..]);
    tail = ra
        .graphemes(true)
        .rev()
        .zip(rb.graphemes(true).rev())
        .take_while(|(x, y)| x == y)
        .map(|(g, _)| g.len())
        .sum();
    (head, tail, counted, u16_counted)
}

/// Fast-path grapheme offset table when every character is standalone printable ASCII or CJK (`0xE4..=0xE9`).
fn fast_bmp_offsets(s: &str, start: usize) -> Option<Vec<usize>> {
    let bytes = s.as_bytes();
    let (mut i, mut count) = (0, 0usize);
    while i < bytes.len() {
        let b = bytes[i];
        if (0x20..=0x7e).contains(&b) {
            i += 1;
            count += 1;
        } else if (0xe4..=0xe9).contains(&b) {
            i += 3;
            count += 1;
        } else {
            return None;
        }
    }
    Some((start..=start + count).collect())
}

fn offsets(s: &str, start: usize) -> Vec<usize> {
    if let Some(fast) = fast_bmp_offsets(s, start) {
        return fast;
    }
    let mut out = Vec::with_capacity(s.len().min(4096) + 1);
    out.push(start);
    let mut n = start;
    for g in s.graphemes(true) {
        n += utf16_len(g);
        out.push(n);
    }
    out
}

fn local_utf16_is_global_boundary(full: &str, win_start: usize, local_units: usize) -> bool {
    let mut units = 0;
    for (at, c) in full[win_start..].char_indices() {
        if units == local_units {
            return is_boundary(full, win_start + at);
        }
        if units > local_units {
            return false;
        }
        units += c.len_utf16();
    }
    units == local_units && is_boundary(full, full.len())
}

pub fn prefix(a: &[u16], b: &[u16]) -> usize {
    a.iter().zip(b).take_while(|(a, b)| a == b).count()
}

pub fn suffix(a: &[u16], b: &[u16], head: usize) -> usize {
    a.iter()
        .rev()
        .zip(b.iter().rev())
        .take(a.len().min(b.len()) - head)
        .take_while(|(a, b)| a == b)
        .count()
}

pub fn quick(a: &[u16], b: &[u16]) -> Edit {
    let mut h = prefix(a, b);
    if h > 0 && (0xd800..=0xdbff).contains(&a[h - 1]) {
        h -= 1;
    }
    let mut t = suffix(a, b, h);
    if t > 0 && (0xdc00..=0xdfff).contains(&a[a.len() - t]) {
        t -= 1;
    }
    Edit {
        start: h,
        new_start: h,
        deleted: a[h..a.len() - t].to_vec(),
        inserted: b[h..b.len() - t].to_vec(),
        ambiguous: false,
    }
}

pub(crate) fn quick_utf8(a: &str, b: &str) -> (usize, usize, usize) {
    let (ab, bb) = (a.as_bytes(), b.as_bytes());
    let mut h = common_prefix_bytes(ab, bb);
    while !a.is_char_boundary(h) || !b.is_char_boundary(h) {
        h -= 1;
    }
    let mut t = common_suffix_bytes(&ab[h..], &bb[h..]);
    while !a.is_char_boundary(a.len() - t) || !b.is_char_boundary(b.len() - t) {
        t -= 1;
    }
    (h, a.len() - t, b.len() - t)
}

pub fn between(before: &str, after: &str, max_distance: usize) -> Diff {
    between_spans_known(before, after, max_distance, None, false).diff
}

pub fn between_spans(before: &str, after: &str, max_distance: usize) -> SpanDiff {
    between_spans_known(before, after, max_distance, None, true)
}

pub(crate) fn between_spans_known(
    before: &str,
    after: &str,
    max_distance: usize,
    known_prev_units: Option<usize>,
    need_totals: bool,
) -> SpanDiff {
    let (head, tail, counted, u16_counted) = common_graphemes_fused(before, after);
    if head == before.len() && before.len() == after.len() {
        return SpanDiff {
            diff: Diff {
                exact: true,
                coarse: false,
                edits: vec![],
            },
            unchanged: true,
            head,
            tail: 0,
            win_start: head,
            win_offset_units: u16_counted,
            prev_units: known_prev_units.unwrap_or(u16_counted),
            next_units: known_prev_units.unwrap_or(u16_counted),
        };
    }
    let mid_a_bytes = before.len() - tail - head;
    let mid_b_bytes = after.len() - tail - head;
    let mut back = head;
    if mid_b_bytes == 0 && mid_a_bytes > 0 {
        let ab = before.as_bytes();
        while back > 0 && ab[back - 1] == ab[back - 1 + mid_a_bytes] {
            back -= 1;
        }
        while !before.is_char_boundary(back) {
            back += 1;
        }
        back = prev_boundary(before, back);
    }
    let win_start = step_prev_grapheme(before, back);
    let win_tail = if tail > 0 {
        tail - before[before.len() - tail..]
            .chars()
            .next()
            .unwrap()
            .len_utf8()
    } else {
        0
    };
    let win_offset_units = if win_start >= counted {
        u16_counted + utf16_len_bytes(&before.as_bytes()[counted..win_start])
    } else {
        u16_counted - utf16_len_bytes(&before.as_bytes()[win_start..counted])
    };
    let head_local_units = utf16_len_bytes(&before.as_bytes()[win_start..head]);
    let head_units = win_offset_units + head_local_units;

    let a: Vec<u16> = before[win_start..before.len() - win_tail]
        .encode_utf16()
        .collect();
    let b: Vec<u16> = after[win_start..after.len() - win_tail]
        .encode_utf16()
        .collect();
    let (prev_units, next_units) = if let Some(pu) = known_prev_units {
        (pu, (pu + b.len()) - a.len())
    } else if !need_totals {
        (0, 0)
    } else {
        let tail_u = utf16_len(&before[before.len() - win_tail..]);
        (
            win_offset_units + a.len() + tail_u,
            win_offset_units + b.len() + tail_u,
        )
    };

    let aa = offsets(&before[head..before.len() - tail], head_local_units);
    let bb = offsets(&after[head..after.len() - tail], head_local_units);
    let (n, m) = (aa.len() - 1, bb.len() - 1);
    let eq = |x: usize, y: usize| a[aa[x]..aa[x + 1]] == b[bb[y]..bb[y + 1]];
    let make = |s: usize, e: usize, ns: usize, ne: usize| Edit {
        start: win_offset_units + s,
        new_start: win_offset_units + ns,
        deleted: a[s..e].to_vec(),
        inserted: b[ns..ne].to_vec(),
        ambiguous: (s > 0
            && ns > 0
            && e > 0
            && ne > 0
            && a[s - 1] == a[e - 1]
            && b[ns - 1] == b[ne - 1])
            || (e < a.len()
                && ne < b.len()
                && s < a.len()
                && ns < b.len()
                && a[s] == a[e]
                && b[ns] == b[ne]),
    };

    let wrap = |diff: Diff| SpanDiff {
        diff,
        unchanged: false,
        head,
        tail,
        win_start,
        win_offset_units,
        prev_units,
        next_units,
    };

    if n == 0 || m == 0 {
        let (mut s, mut e, mut ns) = (aa[0], aa[n], bb[0]);
        if m == 0 {
            let d = e - s;
            let boundary = |u: u16| {
                char::from_u32(u as u32).is_some_and(|c| {
                    c.is_whitespace() || (!c.is_alphanumeric() && !c.is_ascii_control())
                })
            };
            let (mut best, mut score, mut p) = (s, -1, s);
            loop {
                let splits = (0xdc00..=0xdfff).contains(&a[p])
                    || (p + d < a.len() && (0xdc00..=0xdfff).contains(&a[p + d]));
                let q = if win_offset_units + p == 0 || boundary(a[p - 1]) {
                    2
                } else {
                    0
                } + if boundary(a[p + d - 1]) { 1 } else { 0 };
                if !splits && q > score {
                    best = p;
                    score = q;
                }
                if p == 0 || a[p - 1] != a[p - 1 + d] {
                    break;
                }
                p -= 1;
            }
            if best != s
                && local_utf16_is_global_boundary(before, win_start, best)
                && local_utf16_is_global_boundary(before, win_start, best + d)
                && local_utf16_is_global_boundary(after, win_start, best)
            {
                s = best;
                e = best + d;
                ns = best;
            }
        }
        return wrap(Diff {
            exact: true,
            coarse: false,
            edits: vec![make(s, e, ns, ns + bb[m] - bb[0])],
        });
    }

    let coarse = || {
        wrap(Diff {
            exact: true,
            coarse: true,
            edits: vec![Edit {
                start: head_units,
                new_start: head_units,
                deleted: a[head_local_units..aa[n]].to_vec(),
                inserted: b[head_local_units..bb[m]].to_vec(),
                ambiguous: true,
            }],
        })
    };
    const CELL_LIMIT: usize = 4 * 1024 * 1024;
    let min_d = n.abs_diff(m);
    if min_d > max_distance
        || min_d
            .saturating_add(1)
            .saturating_mul(min_d.saturating_add(3))
            > CELL_LIMIT
    {
        return coarse();
    }
    let max = max_distance.min(n + m);
    let offset = max as isize + 1;
    let mut v = vec![0isize; 2 * max + 3];
    let mut trace = Vec::new();
    let (mut cells, mut work, mut found) = (0, 0, None);
    for d in 0..=max {
        cells += 2 * d + 3;
        if cells > CELL_LIMIT {
            return coarse();
        }
        for k in (-(d as isize)..=d as isize).step_by(2) {
            work += 1;
            if work > 8 * 1024 * 1024 {
                return coarse();
            }
            let idx = (offset + k) as usize;
            let mut x = if k == -(d as isize) || (k != d as isize && v[idx - 1] < v[idx + 1]) {
                v[idx + 1]
            } else {
                v[idx - 1] + 1
            };
            let mut y = x - k;
            while x < n as isize && y < m as isize && eq(x as usize, y as usize) {
                x += 1;
                y += 1;
                work += 1;
                if work > 8 * 1024 * 1024 {
                    return coarse();
                }
            }
            v[idx] = x;
            if x >= n as isize && y >= m as isize {
                found = Some(d);
                break;
            }
        }
        trace.push(
            v[(offset - d as isize - 1) as usize..=(offset + d as isize + 1) as usize].to_vec(),
        );
        if found.is_some() {
            break;
        }
    }
    let Some(found) = found else { return coarse() };
    let (mut x, mut y) = (n as isize, m as isize);
    let mut reverse = Vec::with_capacity(n + m);
    for d in (1..=found).rev() {
        let k = x - y;
        let prev = |k: isize| trace[d - 1][(k + d as isize) as usize];
        let pk = if k == -(d as isize) || (k != d as isize && prev(k - 1) < prev(k + 1)) {
            k + 1
        } else {
            k - 1
        };
        let px = prev(pk);
        let py = px - pk;
        while x > px && y > py {
            reverse.push(b'=');
            x -= 1;
            y -= 1;
        }
        if x == px {
            reverse.push(b'+');
            y -= 1;
        } else {
            reverse.push(b'-');
            x -= 1;
        }
    }
    while x > 0 && y > 0 {
        reverse.push(b'=');
        x -= 1;
        y -= 1;
    }
    reverse.reverse();
    let (mut ai, mut bi, mut start, mut edits) = (0, 0, None, vec![]);
    for op in reverse {
        if op == b'=' {
            if let Some((sa, sb)) = start.take() {
                edits.push(make(aa[sa], aa[ai], bb[sb], bb[bi]));
            }
            ai += 1;
            bi += 1;
        } else {
            if start.is_none() {
                start = Some((ai, bi));
            }
            if op == b'-' {
                ai += 1;
            } else {
                bi += 1;
            }
        }
    }
    if let Some((sa, sb)) = start {
        edits.push(make(aa[sa], aa[ai], bb[sb], bb[bi]));
    }
    wrap(Diff {
        exact: true,
        coarse: false,
        edits,
    })
}

pub fn context_before(s: &[u16], end: usize) -> String {
    let mut a = &s[end.saturating_sub(24)..end];
    if let Some(i) = a.iter().rposition(|c| *c == 10 || *c == 13) {
        a = &a[i + 1..];
    }
    if a.first().is_some_and(|c| (0xdc00..=0xdfff).contains(c)) {
        a = &a[1..];
    }
    text(a)
}

pub fn context_after(s: &[u16], start: usize) -> String {
    let mut a = &s[start..s.len().min(start + 24)];
    if let Some(i) = a.iter().position(|c| *c == 10 || *c == 13) {
        a = &a[..i];
    }
    if a.last().is_some_and(|c| (0xd800..=0xdbff).contains(c)) {
        a = &a[..a.len() - 1];
    }
    text(a)
}

pub(crate) fn utf16_to_byte(
    s: &str,
    base_byte: usize,
    base_units: usize,
    target_units: usize,
) -> usize {
    let mut u = base_units;
    for (off, c) in s[base_byte..].char_indices() {
        if u >= target_units {
            return base_byte + off;
        }
        u += c.len_utf16();
    }
    s.len()
}

pub(crate) fn context_before_at(s: &str, byte_end: usize) -> String {
    let prefix = &s[..byte_end];
    let mut units = 0;
    let mut start = byte_end;
    for (idx, c) in prefix.char_indices().rev() {
        if c == '\n' || c == '\r' || units + c.len_utf16() > 24 {
            break;
        }
        units += c.len_utf16();
        start = idx;
    }
    prefix[start..].to_owned()
}

pub(crate) fn context_after_at(s: &str, byte_start: usize) -> String {
    let suffix = &s[byte_start..];
    let mut units = 0;
    let mut end = 0;
    for (idx, c) in suffix.char_indices() {
        if c == '\n' || c == '\r' || units + c.len_utf16() > 24 {
            break;
        }
        units += c.len_utf16();
        end = idx + c.len_utf8();
    }
    suffix[..end].to_owned()
}
