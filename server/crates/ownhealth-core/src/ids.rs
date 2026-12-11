//! Short public ids. `src_` ids are the citation ids shown over MCP (`^src_[a-z0-9_]+$`).

use rand::RngExt;

/// No l, o, 0, 1.
pub const ALPHABET: &[u8] = b"abcdefghijkmnpqrstuvwxyz23456789";

pub fn short(n: usize) -> String {
    let mut rng = rand::rng();
    (0..n)
        .map(|_| ALPHABET[rng.random_range(0..ALPHABET.len())] as char)
        .collect()
}

pub fn new_src_id() -> String {
    format!("src_{}", short(8))
}

/// The whole string must match `^src_[a-z0-9_]+$` (a trailing newline does not slip through).
pub fn is_src_id(value: &str) -> bool {
    value.strip_prefix("src_").is_some_and(|rest| {
        !rest.is_empty()
            && rest
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
    })
}

/// `secrets.token_hex(n)`.
pub fn token_hex(n: usize) -> String {
    let mut b = vec![0u8; n];
    rand::fill(&mut b[..]);
    hex::encode(b)
}

/// A keyed shuffle of the numbers below 2^52 onto 1 to 2^52 (exact in JavaScript, and never 0): an
/// internal row number goes out as [`Permute52::hide`] and comes back through [`Permute52::reveal`]. Two numbers a person saw then
/// say nothing about how many rows other households added in between. A four-round Feistel network
/// over two 26-bit halves, its round function a hash of the key.
#[derive(Clone)]
pub struct Permute52 {
    key: [u8; 32],
}

const HALF: u32 = 26;
const MASK: u64 = (1 << HALF) - 1;

impl Permute52 {
    /// `purpose` keeps two kinds of number apart under one secret.
    pub fn new(secret: &str, purpose: &str) -> Self {
        use sha2::{Digest, Sha256};
        let mut h = Sha256::new();
        h.update(b"ownhealth.permute52\0");
        h.update(purpose.as_bytes());
        h.update(b"\0");
        h.update(secret.as_bytes());
        Permute52 {
            key: h.finalize().into(),
        }
    }

    fn round(&self, i: u8, half: u64) -> u64 {
        use sha2::{Digest, Sha256};
        let mut h = Sha256::new();
        h.update(self.key);
        h.update([i]);
        h.update(half.to_be_bytes());
        let d = h.finalize();
        u64::from_be_bytes([0, 0, 0, 0, d[0], d[1], d[2], d[3]]) & MASK
    }

    /// The number shown for `n` (0 <= n < 2^52; anything else is returned as it is).
    pub fn hide(&self, n: i64) -> i64 {
        let Ok(v) = u64::try_from(n) else { return n };
        if v >> (2 * HALF) != 0 {
            return n;
        }
        let (mut l, mut r) = (v >> HALF, v & MASK);
        for i in 0..4 {
            (l, r) = (r, l ^ self.round(i, r));
        }
        ((l << HALF) | r) as i64 + 1
    }

    /// The number `hide` turned into `shown` (1 <= shown <= 2^52; anything else is returned as it is).
    pub fn reveal(&self, shown: i64) -> i64 {
        let Some(v) = u64::try_from(shown).ok().and_then(|v| v.checked_sub(1)) else {
            return shown;
        };
        if v >> (2 * HALF) != 0 {
            return shown;
        }
        let (mut l, mut r) = (v >> HALF, v & MASK);
        for i in (0..4).rev() {
            (l, r) = (r ^ self.round(i, l), l);
        }
        ((l << HALF) | r) as i64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permute52_is_a_keyed_bijection() {
        let p = Permute52::new("secret", "audit");
        let q = Permute52::new("secret", "jobs");
        let shown: Vec<i64> = (1..2000).map(|n| p.hide(n)).collect();
        for (n, s) in (1..2000).zip(&shown) {
            assert_eq!(p.reveal(*s), n);
            assert!((1..=1 << 52).contains(s));
        }
        for n in [0, (1 << 52) - 1] {
            assert_eq!(p.reveal(p.hide(n)), n);
            assert!((1..=1 << 52).contains(&p.hide(n)));
        }
        let distinct: std::collections::BTreeSet<_> = shown.iter().collect();
        assert_eq!(distinct.len(), shown.len());
        // consecutive rows do not look consecutive, and another purpose shows other numbers
        assert!(shown.windows(2).filter(|w| (w[1] - w[0]).abs() == 1).count() < 5);
        assert_ne!(q.hide(1), p.hide(1));
    }

    #[test]
    fn a_src_id_with_a_trailing_newline_is_refused() {
        assert!(is_src_id("src_abc") && !is_src_id("src_abc\n") && !is_src_id("src_") && !is_src_id("src_A"));
        let id = new_src_id();
        assert!(is_src_id(&id) && id.len() == 12);
        assert_eq!(token_hex(4).len(), 8);
    }
}
