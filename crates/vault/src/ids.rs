//! Replica-unique id allocation (CONTRACT).
//!
//! Feature / tab / instance / mate / connector / folder ids are `u64`. Two branches or two
//! offline nodes that both allocate from a shared counter would collide and break merges, so
//! every engine session allocates `(salt << 32) | counter` with a random 21-bit non-zero salt
//! (ids stay below 2^53, JSON/JS safe). Legacy small ids (< 2^32) remain valid.
//! NOTE: ids may exceed u32 – never cast feature ids to u32 (derived part ids must be hashed).

#[derive(Clone, Debug)]
pub struct IdAllocator {
    salt: u64,
    counter: u32,
}

impl IdAllocator {
    /// New allocator with a random salt. `existing_max_counter` lets a reopened session keep
    /// counting after ids it already issued with the same salt (pass 0 for a fresh salt).
    pub fn new_random() -> Self {
        let mut b = [0u8; 4];
        getrandom::getrandom(&mut b).expect("OS RNG unavailable");
        let salt = (u32::from_le_bytes(b) as u64 & 0x1F_FFFF).max(1);
        Self { salt, counter: 0 }
    }

    pub fn with_salt(salt: u64) -> Self {
        Self { salt: (salt & 0x1F_FFFF).max(1), counter: 0 }
    }

    pub fn salt(&self) -> u64 {
        self.salt
    }

    pub fn next_id(&mut self) -> u64 {
        self.counter = self.counter.checked_add(1).expect("id space exhausted for this salt");
        (self.salt << 32) | self.counter as u64
    }

    /// Skip past ids already used with this salt (e.g. after loading a state).
    pub fn observe(&mut self, id: u64) {
        if id >> 32 == self.salt {
            self.counter = self.counter.max(id as u32);
        }
    }
}

/// Stable 31-bit id for a part derived from an external/derived feature:
/// `0x8000_0000 | hash(feature_id, source_part_id) & 0x7FFF_FFFF` (never collides with
/// kernel-assigned small part ids).
pub fn derived_part_id(feature_id: u64, source_part_id: u32) -> u32 {
    let mut bytes = [0u8; 12];
    bytes[..8].copy_from_slice(&feature_id.to_le_bytes());
    bytes[8..].copy_from_slice(&source_part_id.to_le_bytes());
    let h = blake3::hash(&bytes);
    let v = u32::from_le_bytes([h.as_bytes()[0], h.as_bytes()[1], h.as_bytes()[2], h.as_bytes()[3]]);
    0x8000_0000 | (v & 0x7FFF_FFFF)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ids_are_salted_and_js_safe() {
        let mut a = IdAllocator::with_salt(0x1F_FFFF);
        let id = a.next_id();
        assert!(id < (1u64 << 53));
        assert_eq!(id >> 32, 0x1F_FFFF);
        let mut b = IdAllocator::with_salt(7);
        assert_ne!(a.next_id(), b.next_id());
        assert!(derived_part_id(1, 2) >= 0x8000_0000);
        assert_eq!(derived_part_id(9, 3), derived_part_id(9, 3));
    }
}
