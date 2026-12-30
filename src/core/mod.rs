pub mod diff;
pub mod draft_groups;
pub mod engine;
pub mod image_store;
pub mod model;
pub mod ranking;
pub mod revision;
pub mod session;
pub mod store;
pub mod vault;
pub use model::*;

pub const TICKS_PER_MS: i64 = 10_000;
pub const TICKS_PER_SEC: i64 = 10_000_000;
const EPOCH_TICKS: i64 = 621_355_968_000_000_000;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct Millis(pub u64);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct Ticks(pub i64);

impl Ticks {
    #[inline]
    pub fn minus_age(self, age: Millis) -> Option<Self> {
        (age.0 <= 2_592_000_000).then(|| Self(self.0.saturating_sub(age.0 as i64 * TICKS_PER_MS)))
    }
    #[inline]
    pub fn to_unix_millis(self) -> i64 {
        (self.0 - EPOCH_TICKS) / TICKS_PER_MS
    }
}

pub fn now() -> i64 {
    EPOCH_TICKS
        + (std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
            / 100) as i64
}

pub fn id() -> String {
    use aes_gcm::aead::{rand_core::RngCore, OsRng};
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut raw = [0u8; 8];
    OsRng.fill_bytes(&mut raw);
    let mut out = Vec::with_capacity(16);
    for b in raw {
        out.push(HEX[(b >> 4) as usize]);
        out.push(HEX[(b & 0x0f) as usize]);
    }
    unsafe { String::from_utf8_unchecked(out) }
}

/// Exact UTF-16 code-unit length computed directly from valid UTF-8 bytes without decoding chars.
#[inline]
pub fn utf16_len(s: &str) -> usize {
    let bytes = s.as_bytes();
    let mut len = 0usize;
    let (chunks, rem) = bytes.as_chunks::<64>();
    for c in chunks {
        if c.iter().fold(0u8, |a, &b| a | b) < 0x80 {
            len += 64;
        } else {
            for &b in c {
                len += ((b & 0xc0 != 0x80) as usize) + ((b >= 0xf0) as usize);
            }
        }
    }
    for &b in rem {
        len += ((b & 0xc0 != 0x80) as usize) + ((b >= 0xf0) as usize);
    }
    len
}

pub fn units(text: &str) -> Vec<u16> {
    let mut out = Vec::with_capacity(utf16_len(text));
    out.extend(text.encode_utf16());
    out
}

pub fn text(units: &[u16]) -> String {
    String::from_utf16_lossy(units)
}
