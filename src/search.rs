use crate::state::{Chunks, MatchedPath, SearchSnapshot, State};
use fuzzy_rank::core::TopK;
use fuzzy_rank::path::literal::bulk;
use rayon::prelude::*;
use std::cmp::Ordering as CmpOrdering;
use std::sync::Arc;
use std::thread;

const SEARCH_RESULT_LIMIT: usize = 256;
const SEARCH_ABORT_CHECK_INTERVAL: usize = 256;

pub(crate) fn spawn(state: Arc<State>, highlight_matches: bool) {
    thread::spawn(move || {
        let mut cache = SearchCache::default();
        loop {
            let snapshot = state.search_snapshot();
            let version = snapshot.version;
            cache.search(&state, snapshot, highlight_matches);
            state.wait_for_search(version);
        }
    });
}

#[derive(Default)]
struct SearchCache {
    terms: Vec<String>,
    source_version: usize,
    candidates: Vec<Vec<u32>>,
    match_count: usize,
    top_indices: Vec<usize>,
}

struct ChunkResult<'a> {
    top: TopK<RankedMatch<'a>>,
    match_count: usize,
    candidates: Vec<u32>,
}

impl SearchCache {
    fn search(&mut self, state: &State, snapshot: SearchSnapshot, highlight_matches: bool) {
        let terms: Vec<String> = snapshot
            .query
            .split_whitespace()
            .map(str::to_lowercase)
            .collect();
        if terms.is_empty() {
            *self = Self::default();
            state.clear_matches(snapshot.version);
            return;
        }

        let same_source = self.source_version == snapshot.source_version;
        let reusable = same_source && self.terms == terms;
        let scanned = if reusable { self.candidates.len() } else { 0 };
        let can_narrow = same_source && extends_terms(&self.terms, &terms);
        let chunks = &snapshot.chunks;
        let offsets = chunk_offsets(chunks);
        let query = bulk::BulkQuery::new(&terms);
        let check_partial = terms.len() > 1 || terms[0].chars().nth(1).is_some();
        let cancelled = || state.search_abort_version_relaxed() != snapshot.abort_version;

        let results: Option<Vec<_>> = chunks[scanned..]
            .par_iter()
            .enumerate()
            .map(|(index, chunk)| {
                let chunk_idx = scanned + index;
                let previous = can_narrow.then(|| self.candidates.get(chunk_idx)).flatten();
                let count = previous.map_or(chunk.len(), Vec::len);
                let mut result = ChunkResult {
                    top: TopK::new(SEARCH_RESULT_LIMIT),
                    candidates: Vec::new(),
                    match_count: 0,
                };
                for candidate_idx in 0..count {
                    if candidate_idx % SEARCH_ABORT_CHECK_INTERVAL == 0 && cancelled() {
                        return None;
                    }
                    let item_idx =
                        previous.map_or(candidate_idx, |indices| indices[candidate_idx] as usize);
                    let line = &chunk[item_idx];
                    if let Some(rank) =
                        bulk::exact_match_prepared(line.path(), line.prepared(), &query, 0.0)
                    {
                        result.match_count += 1;
                        result.candidates.push(item_idx as u32);
                        result.top.push(RankedMatch {
                            rank,
                            index: offsets[chunk_idx] + item_idx,
                        });
                    } else if check_partial
                        && line
                            .prepared()
                            .contains_ordered_query_chars(line.path(), &terms)
                    {
                        result.candidates.push(item_idx as u32);
                    }
                }
                Some(result)
            })
            .collect();

        let Some(results) = results.filter(|_| !cancelled()) else {
            return;
        };
        let mut top = TopK::new(SEARCH_RESULT_LIMIT);
        let (mut candidates, mut match_count) = if reusable {
            // Rebuild at most the previous top 256 rank keys, whose paths belong
            // to the immutable prefix of the current source.
            for &index in &self.top_indices {
                let chunk_idx = offsets.partition_point(|&offset| offset <= index) - 1;
                let line = &chunks[chunk_idx][index - offsets[chunk_idx]];
                let rank = bulk::exact_match_prepared(line.path(), line.prepared(), &query, 0.0)
                    .expect("cached result belongs to the same query and source");
                top.push(RankedMatch { rank, index });
            }
            (std::mem::take(&mut self.candidates), self.match_count)
        } else {
            (Vec::with_capacity(chunks.len()), 0)
        };

        for result in results {
            top = top.merge(result.top);
            match_count += result.match_count;
            candidates.push(result.candidates);
        }
        let top = top.into_sorted();
        let top_indices = top.iter().map(|matched| matched.index).collect();
        // An append can supersede publication while leaving this chunk prefix
        // valid for the next search.
        *self = Self {
            terms,
            source_version: snapshot.source_version,
            candidates,
            match_count,
            top_indices,
        };
        if state.search_version_relaxed() == snapshot.version {
            let matches = top
                .into_iter()
                .map(|matched| MatchedPath {
                    index: matched.index,
                    indices: if highlight_matches {
                        match_indices(matched.rank.path, &self.terms)
                    } else {
                        Vec::new()
                    },
                })
                .collect();
            state.publish_matches(snapshot.version, matches, match_count);
        }
    }
}

fn extends_terms(previous: &[String], next: &[String]) -> bool {
    let Some((last, prefix)) = previous.split_last() else {
        return false;
    };
    next.len() >= previous.len()
        && next[..prefix.len()] == *prefix
        && next[prefix.len()].starts_with(last)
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

impl PartialEq for RankedMatch<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.compare(other).is_eq()
    }
}

impl Eq for RankedMatch<'_> {}

impl PartialOrd for RankedMatch<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<CmpOrdering> {
        Some(self.cmp(other))
    }
}

impl Ord for RankedMatch<'_> {
    fn cmp(&self, other: &Self) -> CmpOrdering {
        self.compare(other)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incremental_search_finds_new_compounds_and_handles_unicode_lowercasing() {
        let state = State::new(
            vec![Arc::new(vec![
                "/ab/xyz".into(),
                "/abx".into(),
                "/\u{3bf}\u{3c3}\u{3b1}".into(),
            ])],
            3,
            3,
        );
        let mut cache = SearchCache::default();
        for (query, expected) in [
            ("abx", vec![1]),
            ("abxy", vec![0]),
            ("\u{39f}\u{3a3}", vec![]),
            ("\u{39f}\u{3a3}\u{391}", vec![2]),
        ] {
            state.update_query(|input| *input = query.into());
            cache.search(&state, state.search_snapshot(), false);
            assert_eq!(cache.top_indices, expected, "{query}");
            assert_eq!(state.view_snapshot().match_count, expected.len());
        }
    }

    #[test]
    fn appended_chunks_reuse_completed_work_and_merge_to_the_same_top_k() {
        let paths = (0..300)
            .map(|i| format!("/projects/{i}/application"))
            .collect();
        let state = State::new(vec![Arc::new(paths)], 300, 300);
        state.update_query(|query| query.push_str("app"));
        let mut cache = SearchCache::default();
        let old_snapshot = state.search_snapshot();
        state.append_chunk(vec!["/app".into(), "/other".into()], true);
        assert_eq!(
            old_snapshot.abort_version,
            state.search_abort_version_relaxed()
        );

        cache.search(&state, old_snapshot, false);
        assert_eq!(cache.match_count, 300);
        assert!(state.view_snapshot().matches.is_empty());
        cache.search(&state, state.search_snapshot(), false);
        assert_eq!(cache.match_count, 301);
        assert_eq!(cache.top_indices[0], 300);
        assert_eq!(cache.top_indices.len(), SEARCH_RESULT_LIMIT);

        let mut full = SearchCache::default();
        full.search(&state, state.search_snapshot(), false);
        assert_eq!(cache.top_indices, full.top_indices);
        assert_eq!(cache.candidates, full.candidates);

        state.replace_chunks(vec![Arc::new(vec!["/application".into()])]);
        cache.search(&state, state.search_snapshot(), false);
        assert_eq!(cache.match_count, 1);
        assert_eq!(cache.top_indices, vec![0]);
    }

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

        let mut top = TopK::new(2);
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
