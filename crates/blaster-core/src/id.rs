//! Stable, deterministic node identifiers.
//!
//! IDs must be identical across process restarts, machines and Rust versions,
//! so `std::hash` (randomised SipHash) is unsuitable. We use 64-bit FNV-1a over
//! the identity parts joined by an ASCII unit separator (0x1F) so that
//! `("ab","c")` and `("a","bc")` never collide by construction.

const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;
const SEP: u8 = 0x1f;

/// FNV-1a 64 over `parts`, separated by 0x1F.
pub fn fnv1a(parts: &[&str]) -> u64 {
    let mut h = FNV_OFFSET;
    for (i, p) in parts.iter().enumerate() {
        if i > 0 {
            h ^= SEP as u64;
            h = h.wrapping_mul(FNV_PRIME);
        }
        for b in p.bytes() {
            h ^= b as u64;
            h = h.wrapping_mul(FNV_PRIME);
        }
    }
    h
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_vector() {
        // Reference value for FNV-1a 64 of "a".
        assert_eq!(fnv1a(&["a"]), 0xaf63_dc4c_8601_ec8c);
    }

    #[test]
    fn separator_prevents_concat_collisions() {
        assert_ne!(fnv1a(&["ab", "c"]), fnv1a(&["a", "bc"]));
        assert_ne!(fnv1a(&["abc"]), fnv1a(&["ab", "c"]));
    }

    #[test]
    fn deterministic() {
        assert_eq!(fnv1a(&["Function", "go", "orders", "orders.GetOrder"]), fnv1a(&["Function", "go", "orders", "orders.GetOrder"]));
    }
}
