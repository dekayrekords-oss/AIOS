use core::ops::{BitOrAssign, RangeInclusive};

use aios_service_proto::ids::OpCode;
use aios_service_proto::op::MAX_OPS;

/// A 256-bit set of operation codes — exactly the closure of a service's
/// declared `OpTable`, never free-form bits.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Default, Debug)]
pub struct OpSet([u64; 4]);

impl OpSet {
    pub const fn new() -> Self {
        Self([0; 4])
    }

    pub const fn from_range(range: RangeInclusive<u16>) -> Self {
        let mut s = Self([0; 4]);
        let mut i = *range.start();
        loop {
            s.insert(i);
            if i == *range.end() {
                break;
            }
            i += 1;
        }
        s
    }

    pub const fn insert(&mut self, code: u16) {
        self.0[(code as usize) >> 6] |= 1u64 << (code as usize & 63);
    }

    pub const fn contains(&self, code: OpCode) -> bool {
        let i = code.0 as usize;
        (self.0[i >> 6] >> (i & 63)) & 1 == 1
    }

    pub const fn is_empty(&self) -> bool {
        self.0[0] | self.0[1] | self.0[2] | self.0[3] == 0
    }

    pub const fn max_op(&self) -> Option<u16> {
        if self.is_empty() {
            return None;
        }
        let mut best = 0;
        let mut i = 0;
        while i < MAX_OPS {
            if self.contains(OpCode(i)) {
                best = i;
            }
            i += 1;
        }
        Some(best)
    }
}

impl BitOrAssign for OpSet {
    fn bitor_assign(&mut self, rhs: Self) {
        self.0[0] |= rhs.0[0];
        self.0[1] |= rhs.0[1];
        self.0[2] |= rhs.0[2];
        self.0[3] |= rhs.0[3];
    }
}

#[cfg(test)]
mod tests {
    use super::OpSet;
    use aios_service_proto::ids::op;

    #[test]
    fn insert_contains() {
        let mut s = OpSet::new();
        s.insert(1);
        s.insert(255);
        assert!(s.contains(op(1)));
        assert!(s.contains(op(255)));
        assert!(!s.contains(op(2)));
    }

    #[test]
    fn range_and_union() {
        let r = OpSet::from_range(1..=3);
        assert!(r.contains(op(1)) && r.contains(op(3)));
        assert!(!r.contains(op(4)));

        let mut s = OpSet::new();
        s.insert(9);
        s |= r;
        assert!(s.contains(op(1)) && s.contains(op(9)));
    }

    #[test]
    fn empty_and_max() {
        assert!(OpSet::new().is_empty());
        assert_eq!(OpSet::new().max_op(), None);
        let mut s = OpSet::new();
        s.insert(42);
        assert_eq!(s.max_op(), Some(42));
    }
}
