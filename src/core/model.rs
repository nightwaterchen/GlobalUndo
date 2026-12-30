use serde::{Deserialize, Serialize};
use std::{
    borrow::Borrow,
    fmt,
    ops::{Deref, DerefMut},
    sync::{Arc, OnceLock},
};

pub const KIND_DELETION: u8 = 5;
pub const KIND_INPUT: u8 = 6;
pub const KIND_BASELINE: u8 = 7;
pub const KIND_PROMPT: u8 = 8;
pub const KIND_TYPO: u8 = 9;
pub const KIND_CLIPBOARD: u8 = 10;

/// Copy-free inline small string (<= 22 bytes on stack, `Arc<str>` fallback for longer strings).
#[derive(Clone)]
pub enum MiniStr {
    Inline { len: u8, buf: [u8; 22] },
    Heap(Arc<str>),
}

impl Default for MiniStr {
    #[inline]
    fn default() -> Self {
        Self::Inline {
            len: 0,
            buf: [0; 22],
        }
    }
}

impl MiniStr {
    #[inline]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Inline { len, buf } => unsafe {
                std::str::from_utf8_unchecked(&buf[..*len as usize])
            },
            Self::Heap(s) => s,
        }
    }
}

impl Deref for MiniStr {
    type Target = str;
    #[inline]
    fn deref(&self) -> &str {
        self.as_str()
    }
}

impl AsRef<str> for MiniStr {
    #[inline]
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl Borrow<str> for MiniStr {
    #[inline]
    fn borrow(&self) -> &str {
        self.as_str()
    }
}

impl From<&str> for MiniStr {
    #[inline]
    fn from(s: &str) -> Self {
        if s.len() <= 22 {
            let mut buf = [0u8; 22];
            buf[..s.len()].copy_from_slice(s.as_bytes());
            Self::Inline {
                len: s.len() as u8,
                buf,
            }
        } else {
            Self::Heap(s.into())
        }
    }
}

impl From<String> for MiniStr {
    #[inline]
    fn from(s: String) -> Self {
        if s.len() <= 22 {
            Self::from(s.as_str())
        } else {
            Self::Heap(s.into())
        }
    }
}

impl fmt::Debug for MiniStr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.as_str(), f)
    }
}

impl fmt::Display for MiniStr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl PartialEq for MiniStr {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.as_str() == other.as_str()
    }
}
impl Eq for MiniStr {}
impl PartialEq<str> for MiniStr {
    #[inline]
    fn eq(&self, other: &str) -> bool {
        self.as_str() == other
    }
}
impl PartialEq<&str> for MiniStr {
    #[inline]
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}
impl PartialEq<String> for MiniStr {
    #[inline]
    fn eq(&self, other: &String) -> bool {
        self.as_str() == other.as_str()
    }
}

#[derive(Clone, Debug)]
pub(crate) struct TextMeta {
    pub text_hash: u64,
    pub app_hash: u64,
}

#[derive(Clone, Debug)]
pub struct SharedSnapshot(pub(crate) Arc<(Snapshot, OnceLock<TextMeta>)>);

impl Default for SharedSnapshot {
    fn default() -> Self {
        Self::from(Snapshot::default())
    }
}

impl From<Snapshot> for SharedSnapshot {
    #[inline]
    fn from(s: Snapshot) -> Self {
        Self(Arc::new((s, OnceLock::new())))
    }
}

impl Deref for SharedSnapshot {
    type Target = Snapshot;
    #[inline]
    fn deref(&self) -> &Snapshot {
        &self.0 .0
    }
}

impl DerefMut for SharedSnapshot {
    fn deref_mut(&mut self) -> &mut Snapshot {
        if Arc::strong_count(&self.0) != 1 || self.0 .1.get().is_some() {
            self.0 = Arc::new((self.0 .0.clone(), OnceLock::new()));
        }
        &mut Arc::get_mut(&mut self.0).unwrap().0
    }
}

impl PartialEq for SharedSnapshot {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0) || self.0 .0 == other.0 .0
    }
}
impl Eq for SharedSnapshot {}
impl PartialEq<Snapshot> for SharedSnapshot {
    #[inline]
    fn eq(&self, other: &Snapshot) -> bool {
        &self.0 .0 == other
    }
}
impl PartialEq<SharedSnapshot> for Snapshot {
    #[inline]
    fn eq(&self, other: &SharedSnapshot) -> bool {
        self == &other.0 .0
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageMeta {
    pub sha256: String,
    pub width: u32,
    pub height: u32,
    pub byte_size: u32,
    pub format: String,
    pub source_path: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipFormats {
    pub html: Vec<u8>,
    pub rtf: Vec<u8>,
    pub files: Vec<String>,
}

impl ClipFormats {
    pub fn is_empty(&self) -> bool {
        self.html.is_empty() && self.rtf.is_empty() && self.files.is_empty()
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "PascalCase")]
pub struct Snapshot {
    pub id: String,
    pub kind: u8,
    pub created_at: i64,
    pub seen_at: i64,
    pub text: Arc<str>,
    pub app: String,
    pub title: String,
    pub field: String,
    pub event_id: String,
    pub context_before: String,
    pub context_after: String,
    pub source_id: String,
    pub source_start: i32,
    pub input_observed_at: Option<i64>,
    #[serde(default)]
    pub corrected: String,
    #[serde(default)]
    pub image: Option<ImageMeta>,
    #[serde(default)]
    pub formats: Option<Arc<ClipFormats>>,
    #[serde(default)]
    pub sticky_at: i64,
    #[serde(default)]
    pub label: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "PascalCase")]
pub struct Deletion {
    pub id: String,
    pub snapshot_id: String,
    pub at: i64,
    pub state: u8,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "PascalCase")]
pub struct Chain {
    pub id: String,
    pub created_at: i64,
    pub updated_at: i64,
    pub pinned: bool,
    #[serde(default)]
    pub use_count: u32,
    #[serde(default)]
    pub last_used_at: i64,
    #[serde(default)]
    pub category: String,
    pub app: String,
    pub title: String,
    pub field: String,
    pub field_key: String,
    pub versions: Vec<Snapshot>,
    pub deletions: Vec<Deletion>,
}

impl Chain {
    pub fn for_field(id: String, field: &Field, at: i64) -> Self {
        Self {
            id,
            created_at: at,
            updated_at: at,
            app: field.app.clone(),
            title: field.title.clone(),
            field: field.label.clone(),
            field_key: field.key.clone(),
            ..Default::default()
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct Field {
    pub key: String,
    pub app: String,
    pub title: String,
    pub label: String,
}

#[derive(Clone, Debug, Default)]
pub struct Item {
    pub chain: MiniStr,
    pub snapshot: SharedSnapshot,
    pub field_key: MiniStr,
    pub recovered: bool,
    pub pinned: bool,
    pub use_count: u32,
    pub last_used_at: i64,
    pub category: MiniStr,
    pub members: Vec<Item>,
}

impl Item {
    #[inline]
    pub fn active_at(&self) -> i64 {
        self.snapshot.seen_at.max(self.last_used_at)
    }
    pub fn kind_label(&self) -> &'static str {
        match self.snapshot.kind {
            KIND_DELETION => "删除",
            KIND_INPUT => "输入",
            KIND_PROMPT => "收藏",
            KIND_TYPO => "错字",
            KIND_CLIPBOARD => "剪贴板",
            _ => "正文",
        }
    }
    pub fn count(&self) -> usize {
        self.members.len().max(1)
    }
}

#[inline]
pub fn strip_exe(app: &str) -> &str {
    if app.len() >= 4 && app.as_bytes()[app.len() - 4..].eq_ignore_ascii_case(b".exe") {
        &app[..app.len() - 4]
    } else {
        app
    }
}

pub fn process_key(app: &str) -> String {
    strip_exe(app).to_lowercase()
}

/// Expand ASCII/Latin typo fragments to their surrounding word when touching word chars in context,
/// while keeping CJK or standalone edits concise (e.g. `hel` + `ol`/`lo` -> `("helol", "hello")`).
pub fn typo_display_pair(
    wrong: &str,
    corrected: &str,
    before: &str,
    after: &str,
) -> (String, String) {
    let is_word = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '\'';
    let starts_word =
        wrong.chars().next().is_some_and(is_word) || corrected.chars().next().is_some_and(is_word);
    let ends_word = wrong.chars().next_back().is_some_and(is_word)
        || corrected.chars().next_back().is_some_and(is_word);
    let prefix: String = if starts_word {
        let mut chars: Vec<char> = before
            .chars()
            .rev()
            .take_while(|&c| is_word(c))
            .take(20)
            .collect();
        chars.reverse();
        chars.into_iter().collect()
    } else {
        String::new()
    };
    let suffix: String = if ends_word {
        after.chars().take_while(|&c| is_word(c)).take(20).collect()
    } else {
        String::new()
    };
    (
        format!("{prefix}{wrong}{suffix}"),
        format!("{prefix}{corrected}{suffix}"),
    )
}

pub fn history(chains: &[Chain]) -> Vec<Item> {
    history_from(chains.iter())
}

pub fn history_from<'a>(chains: impl IntoIterator<Item = &'a Chain>) -> Vec<Item> {
    let mut result = Vec::new();
    for c in chains {
        let cid = MiniStr::from(c.id.as_str());
        let fkey = MiniStr::from(c.field_key.as_str());
        let category = MiniStr::from(c.category.as_str());
        let first = result.len();
        for s in &c.versions {
            let item = Item {
                chain: cid.clone(),
                snapshot: SharedSnapshot::from(s.clone()),
                field_key: fkey.clone(),
                recovered: c
                    .deletions
                    .iter()
                    .rev()
                    .find(|d| d.snapshot_id == s.id)
                    .is_some_and(|d| d.state == 1),
                pinned: c.pinned,
                use_count: c.use_count,
                last_used_at: c.last_used_at,
                category: category.clone(),
                members: vec![],
            };
            // One event may carry the original pieces of a merged deletion or
            // the draft before a correction. Legacy independent events stay flat.
            let head = &c.versions[0];
            if result.len() > first
                && !s.event_id.is_empty()
                && s.event_id == head.event_id
                && matches!(
                    (head.kind, s.kind),
                    (KIND_INPUT, KIND_BASELINE) | (KIND_DELETION, KIND_DELETION)
                )
            {
                let parent: &mut Item = &mut result[first];
                if parent.members.is_empty() {
                    parent.members.push(parent.clone());
                }
                parent.members.push(item);
            } else {
                result.push(item);
            }
        }
        if let Some(parent) = result.get_mut(first) {
            parent
                .members
                .sort_by_key(|m| std::cmp::Reverse(m.snapshot.seen_at));
        }
    }
    result.sort_by_key(|a| std::cmp::Reverse(a.snapshot.seen_at));
    result
}
