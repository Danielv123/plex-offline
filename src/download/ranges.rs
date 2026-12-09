//! Sets of byte ranges `[a, b)`: what a partial file holds, what is still to fetch.

use std::collections::BTreeMap;

/// Disjoint, non-adjacent byte ranges `[a, b)`.
#[derive(Clone, Default, Debug, PartialEq, Eq)]
pub struct Ranges(BTreeMap<u64, u64>);

impl Ranges {
    pub fn new() -> Self {
        Self::default()
    }

    /// The set of the given ranges (overlapping/adjacent ones merge; empty ones are ignored).
    pub fn from_slice(v: &[(u64, u64)]) -> Self {
        let mut r = Ranges::default();
        for (a, b) in v {
            r.insert(*a, *b);
        }
        r
    }

    pub fn insert(&mut self, a: u64, b: u64) {
        if a >= b {
            return;
        }
        let (mut a, mut b) = (a, b);
        let touching: Vec<(u64, u64)> = self
            .0
            .range(..=b)
            .rev()
            .take_while(|(_, e)| **e >= a)
            .map(|(s, e)| (*s, *e))
            .collect();
        for (s, e) in touching {
            self.0.remove(&s);
            a = a.min(s);
            b = b.max(e);
        }
        self.0.insert(a, b);
    }

    pub fn remove(&mut self, a: u64, b: u64) {
        if a >= b {
            return;
        }
        let overlapping: Vec<(u64, u64)> = self
            .0
            .range(..b)
            .rev()
            .take_while(|(_, e)| **e > a)
            .map(|(s, e)| (*s, *e))
            .collect();
        for (s, e) in overlapping {
            self.0.remove(&s);
            if s < a {
                self.0.insert(s, a);
            }
            if e > b {
                self.0.insert(b, e);
            }
        }
    }

    /// End of the range containing `from` (or ending exactly there), else `from`.
    pub fn contiguous_end(&self, from: u64) -> u64 {
        match self.0.range(..=from).next_back() {
            Some((_, e)) if *e >= from => *e,
            _ => from,
        }
    }

    /// End of the range that contains byte `pos`, if one does (`pos` itself is present).
    pub fn run_end(&self, pos: u64) -> Option<u64> {
        match self.0.range(..=pos).next_back() {
            Some((_, e)) if *e > pos => Some(*e),
            _ => None,
        }
    }

    pub fn contains(&self, pos: u64) -> bool {
        self.run_end(pos).is_some()
    }

    /// Whether every byte of `[a, b)` is present.
    pub fn covers(&self, a: u64, b: u64) -> bool {
        a >= b || self.run_end(a).is_some_and(|e| e >= b)
    }

    /// Whether `other` holds every byte this set holds.
    pub fn is_subset_of(&self, other: &Ranges) -> bool {
        self.0.iter().all(|(a, b)| other.covers(*a, *b))
    }

    pub fn total(&self) -> u64 {
        self.0.iter().map(|(a, b)| b - a).sum()
    }

    /// Bytes present within `[a, b)`.
    pub fn total_in(&self, a: u64, b: u64) -> u64 {
        if a >= b {
            return 0;
        }
        let mut n = 0;
        let start = self.0.range(..=a).next_back().map(|(s, _)| *s).unwrap_or(a);
        for (s, e) in self.0.range(start..b) {
            let (s, e) = ((*s).max(a), (*e).min(b));
            if e > s {
                n += e - s;
            }
        }
        n
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn first(&self) -> Option<(u64, u64)> {
        self.0.iter().next().map(|(a, b)| (*a, *b))
    }

    /// The first part of the set at or after `pos`: `[max(a, pos), b)` of the first range
    /// ending after `pos`.
    pub fn first_from(&self, pos: u64) -> Option<(u64, u64)> {
        if let Some((a, b)) = self.0.range(..=pos).next_back() {
            if *b > pos {
                return Some(((*a).max(pos), *b));
            }
        }
        self.0
            .range(pos..)
            .next()
            .map(|(a, b)| (*a, *b))
    }

    /// The first part of the set inside `[a, b)`.
    pub fn first_in(&self, a: u64, b: u64) -> Option<(u64, u64)> {
        self.first_from(a)
            .filter(|(s, _)| *s < b)
            .map(|(s, e)| (s, e.min(b)))
    }

    pub fn last_end(&self) -> u64 {
        self.0.values().next_back().copied().unwrap_or(0)
    }

    /// The ranges ending above `from`, clipped to start at `from` or later.
    pub fn above(&self, from: u64) -> Vec<(u64, u64)> {
        self.0
            .iter()
            .filter(|(_, b)| **b > from)
            .map(|(a, b)| ((*a).max(from), *b))
            .collect()
    }

    pub fn iter(&self) -> impl Iterator<Item = (u64, u64)> + '_ {
        self.0.iter().map(|(a, b)| (*a, *b))
    }

    pub fn to_vec(&self) -> Vec<(u64, u64)> {
        self.iter().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn download_ranges_set_ops() {
        let mut r = Ranges::default();
        r.insert(10, 20);
        r.insert(30, 40);
        r.insert(20, 25); // adjacent merges
        assert_eq!(r.above(0), vec![(10, 25), (30, 40)]);
        r.insert(5, 35);
        assert_eq!(r.above(0), vec![(5, 40)]);
        r.remove(10, 15);
        assert_eq!(r.above(0), vec![(5, 10), (15, 40)]);
        assert_eq!(r.contiguous_end(5), 10);
        assert_eq!(r.contiguous_end(10), 10);
        assert_eq!(r.contiguous_end(12), 12);
        assert_eq!(r.contiguous_end(0), 0);
        assert_eq!(r.total(), 30);
        assert_eq!(r.above(20), vec![(20, 40)]);
        let mut z = Ranges::default();
        z.insert(0, 0);
        assert_eq!(z.total(), 0);
        assert_eq!(z.contiguous_end(0), 0);
    }

    #[test]
    fn download_ranges_queries() {
        let r = Ranges::from_slice(&[(10, 20), (30, 40), (50, 60)]);
        assert_eq!(r.run_end(10), Some(20));
        assert_eq!(r.run_end(19), Some(20));
        assert_eq!(r.run_end(20), None);
        assert_eq!(r.run_end(5), None);
        assert!(r.covers(12, 20) && !r.covers(12, 21) && r.covers(7, 7));
        assert_eq!(r.first_from(0), Some((10, 20)));
        assert_eq!(r.first_from(15), Some((15, 20)));
        assert_eq!(r.first_from(20), Some((30, 40)));
        assert_eq!(r.first_from(60), None);
        assert_eq!(r.first_in(22, 35), Some((30, 35)));
        assert_eq!(r.first_in(41, 50), None);
        assert_eq!(r.total_in(0, 100), 30);
        assert_eq!(r.total_in(15, 55), 5 + 10 + 5);
        assert_eq!(r.total_in(20, 30), 0);
        let sub = Ranges::from_slice(&[(12, 18), (52, 60)]);
        assert!(sub.is_subset_of(&r) && !r.is_subset_of(&sub));
    }
}
