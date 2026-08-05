use crate::ranking::{RankedMatch, RankedTopK};
use crate::source::chunk_offsets;
use crate::state::State;
use crate::MatchIndices;
use crate::{SEARCH_ABORT_CHECK_INTERVAL, SEARCH_RESULT_LIMIT};
use fuzzy_rank::path::bulk;
use rayon::prelude::*;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

pub(crate) fn spawn(state_search: Arc<State>) {
    thread::spawn(move || {
        let mut last_query_version = 0;
        let mut last_total_len = 0;

        loop {
            thread::sleep(Duration::from_millis(5));

            let current_q_ver = state_search.query_version.load(Ordering::SeqCst);
            let current_total_len = state_search.loaded_len.load(Ordering::SeqCst);

            let q_changed = current_q_ver != last_query_version;
            let h_changed = current_total_len != last_total_len
                && !state_search.query.lock().unwrap().is_empty();

            if q_changed || h_changed {
                last_query_version = current_q_ver;
                last_total_len = current_total_len;

                let (query, chunks) = {
                    let q = state_search.query.lock().unwrap().clone();
                    let c = state_search.chunks.lock().unwrap().clone();
                    (q, c)
                };

                if query.is_empty() {
                    if state_search.query_version.load(Ordering::SeqCst) == current_q_ver {
                        *state_search.matches.lock().unwrap() = Arc::new(Vec::new());
                        state_search.match_count.store(0, Ordering::SeqCst);
                        state_search.selection_index.store(0, Ordering::SeqCst);
                        state_search.ui_version.fetch_add(1, Ordering::SeqCst);
                    }
                    continue;
                }

                let terms: Vec<String> =
                    query.split_whitespace().map(|s| s.to_lowercase()).collect();
                let state_search_par = Arc::clone(&state_search);

                let offsets = chunk_offsets(&chunks);

                let chunk_matches: Vec<(RankedTopK<'_>, usize)> = chunks
                    .par_iter()
                    .enumerate()
                    .filter_map(|(chunk_idx, chunk)| {
                        // ATOMIC ABORT: No more Mutex locking for every chunk!
                        if state_search_par.query_version.load(Ordering::Relaxed) != current_q_ver {
                            return None;
                        }

                        let mut top = RankedTopK::new(SEARCH_RESULT_LIMIT);
                        let mut match_count = 0;

                        for (item_idx, line) in chunk.iter().enumerate() {
                            if item_idx % SEARCH_ABORT_CHECK_INTERVAL == 0
                                && state_search_par.query_version.load(Ordering::Relaxed)
                                    != current_q_ver
                            {
                                break;
                            }

                            if let Some(rank) = bulk::exact_match(line, &terms, 0.0) {
                                match_count += 1;
                                top.push(RankedMatch {
                                    rank,
                                    index: offsets[chunk_idx].saturating_add(item_idx) as u32,
                                });
                            }
                        }
                        Some((top, match_count))
                    })
                    .collect();

                if state_search.query_version.load(Ordering::SeqCst) == current_q_ver {
                    let (top, match_count) = chunk_matches.into_iter().fold(
                        (RankedTopK::new(SEARCH_RESULT_LIMIT), 0usize),
                        |(top, count), (chunk_top, chunk_count)| {
                            (top.merge(chunk_top), count.saturating_add(chunk_count))
                        },
                    );
                    let new_matches = top
                        .into_sorted()
                        .into_iter()
                        .map(|matched| MatchIndices {
                            index: matched.index,
                            score: 0,
                            indices: match_indices(matched.rank.path, &terms),
                            exact: true,
                        })
                        .collect();
                    state_search
                        .match_count
                        .store(match_count, Ordering::SeqCst);
                    *state_search.matches.lock().unwrap() = Arc::new(new_matches);
                    state_search.selection_index.store(0, Ordering::SeqCst);
                    state_search.ui_version.fetch_add(1, Ordering::SeqCst);
                }
            }
        }
    });
}

pub(crate) fn match_indices(line: &str, terms: &[String]) -> Vec<usize> {
    let line_lower = line.to_lowercase();
    let mut indices = Vec::new();
    for term in terms {
        let mut search_start = 0;
        while let Some(pos) = line_lower[search_start..].find(term) {
            let actual_pos = search_start + pos;
            if line_lower.len() == line.len() {
                indices.extend(actual_pos..actual_pos + term.len());
            } else {
                indices.push(actual_pos);
            }
            search_start = actual_pos + term.len();
        }
    }
    indices.sort_unstable();
    indices.dedup();
    indices
}
