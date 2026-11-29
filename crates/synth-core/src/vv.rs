//! Version vectors ([S-VV-1]..[S-VV-4]).
use crate::ShortId;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VersionVector(BTreeMap<ShortId, u64>);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ordering {
    Equal,
    /// `self` dominates `other`.
    Greater,
    Less,
    Concurrent,
}

impl VersionVector {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get(&self, id: ShortId) -> u64 {
        self.0.get(&id).copied().unwrap_or(0)
    }

    pub fn set(&mut self, id: ShortId, v: u64) {
        if v == 0 {
            self.0.remove(&id);
        } else {
            self.0.insert(id, v);
        }
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = (ShortId, u64)> + '_ {
        self.0.iter().map(|(k, v)| (*k, *v))
    }

    /// [S-VV-3]: `VV[d] := max(VV[d] + 1, now_secs)`.
    pub fn bump(&mut self, id: ShortId, now_secs: u64) {
        let next = (self.get(id) + 1).max(now_secs);
        self.set(id, next);
    }

    pub fn bumped(&self, id: ShortId, now_secs: u64) -> Self {
        let mut v = self.clone();
        v.bump(id, now_secs);
        v
    }

    /// [S-VV-4]
    pub fn merge(&self, other: &Self) -> Self {
        let mut out = self.clone();
        for (k, v) in other.iter() {
            if v > out.get(k) {
                out.set(k, v);
            }
        }
        out
    }

    /// [S-VV-2]
    pub fn compare(&self, other: &Self) -> Ordering {
        let mut greater = false;
        let mut less = false;
        let keys = self.0.keys().chain(other.0.keys());
        for k in keys {
            let a = self.get(*k);
            let b = other.get(*k);
            if a > b {
                greater = true;
            } else if a < b {
                less = true;
            }
            if greater && less {
                return Ordering::Concurrent;
            }
        }
        match (greater, less) {
            (false, false) => Ordering::Equal,
            (true, false) => Ordering::Greater,
            (false, true) => Ordering::Less,
            (true, true) => Ordering::Concurrent,
        }
    }

    pub fn dominates_or_equal(&self, other: &Self) -> bool {
        matches!(self.compare(other), Ordering::Equal | Ordering::Greater)
    }
}

impl FromIterator<(ShortId, u64)> for VersionVector {
    fn from_iter<T: IntoIterator<Item = (ShortId, u64)>>(iter: T) -> Self {
        let mut v = VersionVector::new();
        for (k, c) in iter {
            v.set(k, c);
        }
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn vv_strategy() -> impl Strategy<Value = VersionVector> {
        prop::collection::btree_map(0u64..4, 0u64..5, 0..4)
            .prop_map(|m| m.into_iter().map(|(k, v)| (ShortId(k), v)).collect())
    }

    fn flip(o: Ordering) -> Ordering {
        match o {
            Ordering::Greater => Ordering::Less,
            Ordering::Less => Ordering::Greater,
            x => x,
        }
    }

    proptest! {
        // [S-VV-2] antisymmetry of compare
        #[test]
        fn compare_antisymmetric(a in vv_strategy(), b in vv_strategy()) {
            prop_assert_eq!(a.compare(&b), flip(b.compare(&a)));
        }

        // [S-VV-2] Equal iff structurally equal (zeros are normalised away)
        #[test]
        fn equal_iff_eq(a in vv_strategy(), b in vv_strategy()) {
            prop_assert_eq!(a.compare(&b) == Ordering::Equal, a == b);
        }

        // [S-VV-2] transitivity of <=
        #[test]
        fn le_transitive(a in vv_strategy(), b in vv_strategy(), c in vv_strategy()) {
            if b.dominates_or_equal(&a) && c.dominates_or_equal(&b) {
                prop_assert!(c.dominates_or_equal(&a));
            }
        }

        // [S-VV-4] merge laws and merge is the least upper bound
        #[test]
        fn merge_laws(a in vv_strategy(), b in vv_strategy(), c in vv_strategy()) {
            prop_assert_eq!(a.merge(&b), b.merge(&a));
            prop_assert_eq!(a.merge(&b).merge(&c), a.merge(&b.merge(&c)));
            prop_assert_eq!(a.merge(&a), a.clone());
            let m = a.merge(&b);
            prop_assert!(m.dominates_or_equal(&a) && m.dominates_or_equal(&b));
        }

        // [S-VV-3] a bump strictly dominates the previous vector
        #[test]
        fn bump_dominates(a in vv_strategy(), id in 0u64..6, now in 0u64..10) {
            let b = a.bumped(ShortId(id), now);
            prop_assert_eq!(b.compare(&a), Ordering::Greater);
        }
    }

    #[test]
    fn bump_uses_clock_floor() {
        let mut v = VersionVector::new();
        v.bump(ShortId(1), 1_700_000_000);
        assert_eq!(v.get(ShortId(1)), 1_700_000_000);
        v.bump(ShortId(1), 5);
        assert_eq!(v.get(ShortId(1)), 1_700_000_001);
    }

    #[test]
    fn concurrent_detected() {
        let a: VersionVector = [(ShortId(1), 1)].into_iter().collect();
        let b: VersionVector = [(ShortId(2), 1)].into_iter().collect();
        assert_eq!(a.compare(&b), Ordering::Concurrent);
    }
}
