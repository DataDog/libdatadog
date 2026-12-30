// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

use std::hash::BuildHasher;

use hashbrown::HashTable;

use crate::rules_based::BenchBuildHasher;

/// Lists shorter than this are scanned: building and probing a table does not pay off for them.
const MIN_INDEXED_LEN: usize = 2;

/// The values of a `ONE_OF` or `NOT_ONE_OF` condition.
///
/// A membership test compares strings for equality, so a hash table over the values gives the
/// same answer as a scan of the list. The table holds positions into `values`, not copies of
/// the strings.
///
/// Each list hashes with its own random SipHash keys, so a configuration cannot choose values
/// that collide and make building the table quadratic.
#[derive(Clone)]
pub(crate) struct MembershipValues {
    values: Box<[Box<str>]>,
    hasher: BenchBuildHasher,
    /// Positions into `values`, hashed by the string they refer to. `None` for short lists and
    /// for lists that do not fit `u32` positions; these lists are scanned.
    index: Option<HashTable<u32>>,
}

impl MembershipValues {
    pub(crate) fn new(values: Box<[Box<str>]>) -> Self {
        let hasher = BenchBuildHasher::default();
        let index = (values.len() >= MIN_INDEXED_LEN)
            .then(|| build_index(&hasher, &values))
            .flatten();
        Self {
            values,
            hasher,
            index,
        }
    }

    /// Whether `s` equals one of the values.
    pub(crate) fn contains(&self, s: &str) -> bool {
        match &self.index {
            Some(index) => index
                .find(self.hasher.hash_one(s), |&position| {
                    at(&self.values, position) == s
                })
                .is_some(),
            None => self.values.iter().any(|it| it.as_ref() == s),
        }
    }

    pub(crate) fn into_values(self) -> Box<[Box<str>]> {
        self.values
    }

    #[cfg(test)]
    pub(crate) fn is_indexed(&self) -> bool {
        self.index.is_some()
    }
}

/// The value at `position`, a position that `build_index` took from `values`.
fn at(values: &[Box<str>], position: u32) -> &str {
    usize::try_from(position)
        .ok()
        .and_then(|position| values.get(position))
        .map_or("", AsRef::as_ref)
}

fn build_index(hasher: &BenchBuildHasher, values: &[Box<str>]) -> Option<HashTable<u32>> {
    let hash = |s: &str| hasher.hash_one(s);
    let mut index = HashTable::with_capacity(values.len());
    for (position, value) in values.iter().enumerate() {
        let position = u32::try_from(position).ok()?;
        let value = value.as_ref();
        let value_hash = hash(value);
        // A repeated value keeps its first position; any position decides the same membership.
        if index
            .find(value_hash, |&other| at(values, other) == value)
            .is_none()
        {
            index.insert_unique(value_hash, position, |&other| hash(at(values, other)));
        }
    }
    index.shrink_to_fit(|&other| hash(at(values, other)));
    Some(index)
}

impl core::fmt::Debug for MembershipValues {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        self.values.fmt(f)
    }
}

impl PartialEq for MembershipValues {
    fn eq(&self, other: &Self) -> bool {
        self.values == other.values
    }
}

impl From<Box<[Box<str>]>> for MembershipValues {
    fn from(values: Box<[Box<str>]>) -> Self {
        Self::new(values)
    }
}

impl<const N: usize> From<[Box<str>; N]> for MembershipValues {
    fn from(values: [Box<str>; N]) -> Self {
        Self::new(values.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn values(items: &[&str]) -> MembershipValues {
        MembershipValues::new(items.iter().map(|it| Box::from(*it)).collect())
    }

    #[cfg_attr(miri, ignore = "pure membership index logic; no unsafe in path")]
    #[test]
    fn indexes_lists_of_two_or_more() {
        assert!(!values(&[]).is_indexed());
        assert!(!values(&["a"]).is_indexed());
        assert!(values(&["a", "b"]).is_indexed());
    }

    #[cfg_attr(miri, ignore = "pure membership index logic; no unsafe in path")]
    #[test]
    fn contains() {
        for list in [values(&[]), values(&["a"]), values(&["a", "b", "a", ""])] {
            for probe in ["a", "b", "", "c", "A", "a "] {
                let expected = list.values.iter().any(|it| it.as_ref() == probe);
                assert_eq!(
                    list.contains(probe),
                    expected,
                    "{list:?} contains {probe:?}"
                );
            }
        }
    }

    #[cfg_attr(miri, ignore = "pure membership index logic; no unsafe in path")]
    #[test]
    fn large_list() {
        let len = if cfg!(miri) { 500 } else { 10_000 };
        let items: Vec<String> = (0..len).map(|n| format!("acct-{n:05}")).collect();
        let list = MembershipValues::new(items.iter().map(|it| Box::from(it.as_str())).collect());
        assert!(items.iter().all(|it| list.contains(it)));
        assert!(!list.contains(&format!("acct-{len:05}")));
        assert!(!list.contains("ACCT-00001"));
    }
}
