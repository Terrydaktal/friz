use crate::state::{Chunks, MatchedPath, State};
use fuzzy_rank::path::bulk;
use rayon::prelude::*;
use std::cmp::Ordering as CmpOrdering;
use std::collections::BinaryHeap;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

const SEARCH_RESULT_LIMIT: usize = 256;
const SEARCH_ABORT_CHECK_INTERVAL: usize = 256;

pub(crate) fn spawn(state_search: Arc<State>, highlight_matches: bool) {
    thread::spawn(move || {
        let mut last_search_version = 0;
        let mut cache = SearchCache::default();

        loop {
            thread::sleep(Duration::from_millis(5));

            let current_version = state_search.search_version();
            if current_version != last_search_version {
                last_search_version = current_version;

                let (query, chunks, source_version) = state_search.search_snapshot();
                let terms: Vec<String> =
                    query.split_whitespace().map(|s| s.to_lowercase()).collect();

                if terms.is_empty() {
                    cache = SearchCache::default();
                    state_search.clear_matches(current_version);
                    continue;
                }

                let bulk_query = bulk::BulkQuery::new(&terms);
                let previous_candidates = cache
                    .is_prefix_of(&query, source_version)
                    .then_some(&cache.candidates);

                let state_search_par = Arc::clone(&state_search);

                let offsets = chunk_offsets(&chunks);

                let chunk_matches: Vec<(RankedTopK<'_>, usize, Vec<usize>)> = chunks
                    .par_iter()
                    .enumerate()
                    .filter_map(|(chunk_idx, chunk)| {
                        if state_search_par.search_version_relaxed() != current_version {
                            return None;
                        }

                        let mut top = RankedTopK::new(SEARCH_RESULT_LIMIT);
                        let mut match_count = 0;
                        let mut matching_indices = Vec::new();

                        let candidate_indices =
                            previous_candidates.and_then(|candidates| candidates.get(chunk_idx));
                        let indices = candidate_indices
                            .map_or_else(|| 0..chunk.len(), |indices| 0..indices.len());

                        for candidate_idx in indices {
                            let item_idx = candidate_indices
                                .map_or(candidate_idx, |indices| indices[candidate_idx]);
                            if item_idx % SEARCH_ABORT_CHECK_INTERVAL == 0
                                && state_search_par.search_version_relaxed() != current_version
                            {
                                break;
                            }

                            let line = &chunk[item_idx];
                            if let Some(rank) = bulk::exact_match_prepared(
                                line.path(),
                                line.prepared(),
                                &bulk_query,
                                0.0,
                            ) {
                                match_count += 1;
                                matching_indices.push(item_idx);
                                top.push(RankedMatch {
                                    rank,
                                    index: offsets[chunk_idx].saturating_add(item_idx),
                                });
                            }
                        }
                        Some((top, match_count, matching_indices))
                    })
                    .collect();

                if state_search.search_version() == current_version {
                    let mut top = RankedTopK::new(SEARCH_RESULT_LIMIT);
                    let mut match_count: usize = 0;
                    let mut matching_indices = Vec::with_capacity(chunks.len());
                    for (chunk_top, chunk_count, chunk_indices) in chunk_matches {
                        top = top.merge(chunk_top);
                        match_count = match_count.saturating_add(chunk_count);
                        matching_indices.push(chunk_indices);
                    }
                    let new_matches = top
                        .into_sorted()
                        .into_iter()
                        .map(|matched| MatchedPath {
                            index: matched.index,
                            indices: if highlight_matches {
                                match_indices(matched.rank.path, &terms)
                            } else {
                                Vec::new()
                            },
                        })
                        .collect();
                    cache = SearchCache {
                        query,
                        source_version,
                        candidates: matching_indices,
                    };
                    state_search.publish_matches(current_version, new_matches, match_count);
                }
            }
        }
    });
}

#[derive(Default)]
struct SearchCache {
    query: String,
    source_version: usize,
    candidates: Vec<Vec<usize>>,
}

impl SearchCache {
    fn is_prefix_of(&self, query: &str, source_version: usize) -> bool {
        !self.query.is_empty()
            && self.source_version == source_version
            && query.starts_with(&self.query)
    }
}

fn match_indices(line: &str, terms: &[String]) -> Vec<usize> {
    if line.is_ascii() {
        let line_lower = line.to_ascii_lowercase();
        let mut indices = Vec::new();
        for term in terms {
            let mut search_start = 0;
            while let Some(pos) = line_lower[search_start..].find(term) {
                let actual_pos = search_start + pos;
                indices.extend(actual_pos..actual_pos + term.len());
                search_start = actual_pos + term.len();
            }
        }
        indices.sort_unstable();
        indices.dedup();
        return indices;
    }

    let mut line_lower = String::with_capacity(line.len());
    let mut original_chars = Vec::with_capacity(line.chars().count());
    for (original_index, character) in line.char_indices() {
        let folded_start = line_lower.len();
        line_lower.extend(character.to_lowercase());
        original_chars.push((folded_start, line_lower.len(), original_index));
    }

    let mut indices = Vec::new();
    for term in terms {
        let mut search_start = 0;
        while let Some(pos) = line_lower[search_start..].find(term) {
            let match_start = search_start + pos;
            let match_end = match_start + term.len();
            for &(folded_start, folded_end, original_index) in &original_chars {
                if folded_start < match_end && folded_end > match_start {
                    indices.push(original_index);
                }
            }
            search_start = match_end;
        }
    }
    indices.sort_unstable();
    indices.dedup();
    indices
}

fn chunk_offsets(chunks: &Chunks) -> Vec<usize> {
    let mut offsets = Vec::with_capacity(chunks.len());
    let mut next = 0usize;
    for chunk in chunks {
        offsets.push(next);
        next = next.saturating_add(chunk.len());
    }
    offsets
}

struct RankedMatch<'a> {
    rank: bulk::BulkPathMatch<'a>,
    index: usize,
}

impl RankedMatch<'_> {
    fn compare(&self, other: &Self) -> CmpOrdering {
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

struct RankedTopK<'a> {
    limit: usize,
    heap: BinaryHeap<WorstFirst<'a>>,
}

impl<'a> RankedTopK<'a> {
    fn new(limit: usize) -> Self {
        Self {
            limit,
            heap: BinaryHeap::with_capacity(limit),
        }
    }

    fn push(&mut self, candidate: RankedMatch<'a>) {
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

    fn merge(mut self, other: Self) -> Self {
        debug_assert_eq!(self.limit, other.limit);
        for candidate in other.heap {
            self.push(candidate.0);
        }
        self
    }

    fn into_sorted(self) -> Vec<RankedMatch<'a>> {
        let mut matches = self
            .heap
            .into_iter()
            .map(|entry| entry.0)
            .collect::<Vec<_>>();
        matches.sort_unstable_by(|left, right| left.compare(right));
        matches
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranked_top_k_matches_the_full_sort_prefix() {
        let paths = [
            "/home/applications",
            "/home/app",
            "/home/projects/app",
            "/home/applicationlauncher",
        ];
        let keywords = vec!["app".to_string()];

        let mut fully_sorted = paths
            .iter()
            .enumerate()
            .filter_map(|(index, path)| {
                bulk::exact_match(path, &keywords, 0.0).map(|rank| RankedMatch { rank, index })
            })
            .collect::<Vec<_>>();
        fully_sorted.sort_unstable_by(|left, right| left.compare(right));

        let mut top = RankedTopK::new(2);
        for (index, path) in paths.iter().enumerate() {
            if let Some(rank) = bulk::exact_match(path, &keywords, 0.0) {
                top.push(RankedMatch { rank, index });
            }
        }

        let actual = top
            .into_sorted()
            .into_iter()
            .map(|matched| matched.index)
            .collect::<Vec<_>>();
        let expected = fully_sorted
            .into_iter()
            .take(2)
            .map(|matched| matched.index)
            .collect::<Vec<_>>();

        assert_eq!(actual, expected);
    }

    #[test]
    fn match_indices_are_calculated_for_selected_results_only() {
        let terms = vec!["app".to_string(), "launch".to_string()];
        assert_eq!(
            match_indices("applicationlauncher", &terms),
            vec![0, 1, 2, 11, 12, 13, 14, 15, 16]
        );
    }

    #[test]
    fn match_indices_map_unicode_case_folding_back_to_original_bytes() {
        let terms = vec!["i\u{307}s".to_string()];
        assert_eq!(match_indices("İstanbul", &terms), vec![0, 2]);
    }
}
