use std::cmp::Ordering as CmpOrdering;
use std::collections::BinaryHeap;

use fuzzy_rank::path::bulk;

pub(crate) struct RankedMatch<'a> {
    pub(crate) rank: bulk::BulkPathMatch<'a>,
    pub(crate) index: u32,
}

impl RankedMatch<'_> {
    pub(crate) fn compare(&self, other: &Self) -> CmpOrdering {
        self.rank
            .compare(&other.rank)
            .then_with(|| self.index.cmp(&other.index))
    }
}

struct WorstFirst<'a>(RankedMatch<'a>);

impl PartialEq for WorstFirst<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.0.compare(&other.0).is_eq()
    }
}

impl Eq for WorstFirst<'_> {}

impl PartialOrd for WorstFirst<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<CmpOrdering> {
        Some(self.cmp(other))
    }
}

impl Ord for WorstFirst<'_> {
    fn cmp(&self, other: &Self) -> CmpOrdering {
        self.0.compare(&other.0)
    }
}

pub(crate) struct RankedTopK<'a> {
    limit: usize,
    heap: BinaryHeap<WorstFirst<'a>>,
}

impl<'a> RankedTopK<'a> {
    pub(crate) fn new(limit: usize) -> Self {
        Self {
            limit,
            heap: BinaryHeap::with_capacity(limit),
        }
    }

    pub(crate) fn push(&mut self, candidate: RankedMatch<'a>) {
        if self.limit == 0 {
            return;
        }
        if self.heap.len() < self.limit {
            self.heap.push(WorstFirst(candidate));
        } else if candidate.compare(&self.heap.peek().expect("non-empty top-k heap").0)
            == CmpOrdering::Less
        {
            self.heap.pop();
            self.heap.push(WorstFirst(candidate));
        }
    }

    pub(crate) fn merge(mut self, other: Self) -> Self {
        debug_assert_eq!(self.limit, other.limit);
        for candidate in other.heap.into_iter() {
            self.push(candidate.0);
        }
        self
    }

    pub(crate) fn into_sorted(self) -> Vec<RankedMatch<'a>> {
        let mut matches = self
            .heap
            .into_iter()
            .map(|entry| entry.0)
            .collect::<Vec<_>>();
        matches.sort_unstable_by(|left, right| left.compare(right));
        matches
    }
}
