use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};

use fuzzy_rank::path::literal::bulk::PreparedBulkPath;
use rayon::prelude::*;

pub(crate) type Chunks = Vec<Arc<Vec<SourcePath>>>;

pub(crate) struct SourcePath {
    path: String,
    prepared: PreparedBulkPath,
}

impl SourcePath {
    pub(crate) fn new(path: String) -> Self {
        let prepared = PreparedBulkPath::new(&path);
        Self { path, prepared }
    }

    pub(crate) fn path(&self) -> &str {
        &self.path
    }

    pub(crate) fn prepared(&self) -> &PreparedBulkPath {
        &self.prepared
    }
}

pub(crate) struct MatchedPath {
    pub(crate) index: usize,
    pub(crate) indices: Vec<usize>,
}

struct StateData {
    chunks: Chunks,
    total_len: usize,
    loaded_len: usize,
    query: String,
    matches: Arc<Vec<MatchedPath>>,
    match_count: usize,
    selection_index: usize,
}

pub(crate) struct State {
    data: Mutex<StateData>,
    ui_version: AtomicUsize,
    search_version: AtomicUsize,
    search_abort_version: AtomicUsize,
    source_version: AtomicUsize,
    search_wakeup: (Mutex<()>, Condvar),
}

pub(crate) struct ViewSnapshot {
    pub(crate) query: String,
    pub(crate) selection_index: usize,
    pub(crate) matches: Arc<Vec<MatchedPath>>,
    pub(crate) chunks: Chunks,
    pub(crate) total_len: usize,
    pub(crate) loaded_len: usize,
    pub(crate) match_count: usize,
}

pub(crate) struct SearchSnapshot {
    pub(crate) query: String,
    pub(crate) chunks: Chunks,
    pub(crate) source_version: usize,
    pub(crate) version: usize,
    pub(crate) abort_version: usize,
}

impl ViewSnapshot {
    pub(crate) fn is_searching(&self) -> bool {
        query_has_terms(&self.query)
    }

    pub(crate) fn line_at(&self, global_index: usize) -> Option<&str> {
        line_at(&self.chunks, global_index)
    }
}

impl State {
    pub(crate) fn new(
        raw_chunks: Vec<Arc<Vec<String>>>,
        total_len: usize,
        loaded_len: usize,
    ) -> Self {
        Self {
            data: Mutex::new(StateData {
                chunks: prepare_chunks(raw_chunks),
                total_len,
                loaded_len,
                query: String::new(),
                matches: Arc::new(Vec::new()),
                match_count: 0,
                selection_index: 0,
            }),
            ui_version: AtomicUsize::new(1),
            search_version: AtomicUsize::new(1),
            search_abort_version: AtomicUsize::new(1),
            source_version: AtomicUsize::new(1),
            search_wakeup: (Mutex::new(()), Condvar::new()),
        }
    }

    fn data(&self) -> MutexGuard<'_, StateData> {
        self.data
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(crate) fn view_snapshot(&self) -> ViewSnapshot {
        let data = self.data();
        ViewSnapshot {
            query: data.query.clone(),
            selection_index: data.selection_index,
            matches: Arc::clone(&data.matches),
            chunks: data.chunks.clone(),
            total_len: data.total_len,
            loaded_len: data.loaded_len,
            match_count: data.match_count,
        }
    }

    pub(crate) fn search_snapshot(&self) -> SearchSnapshot {
        let data = self.data();
        SearchSnapshot {
            query: data.query.clone(),
            chunks: data.chunks.clone(),
            source_version: self.source_version.load(Ordering::Relaxed),
            version: self.search_version_relaxed(),
            abort_version: self.search_abort_version_relaxed(),
        }
    }

    pub(crate) fn search_version_relaxed(&self) -> usize {
        self.search_version.load(Ordering::Relaxed)
    }

    pub(crate) fn search_abort_version_relaxed(&self) -> usize {
        self.search_abort_version.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(crate) fn search_version(&self) -> usize {
        self.search_version.load(Ordering::SeqCst)
    }

    pub(crate) fn wait_for_search(&self, version: usize) {
        let (lock, wakeup) = &self.search_wakeup;
        let mut guard = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        while self.search_version.load(Ordering::Relaxed) == version {
            guard = wakeup
                .wait(guard)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }

    pub(crate) fn ui_version(&self) -> usize {
        self.ui_version.load(Ordering::SeqCst)
    }

    fn touch_ui(&self) {
        self.ui_version.fetch_add(1, Ordering::SeqCst);
    }

    fn invalidate_search(&self, data: &mut StateData, abort_in_progress: bool) {
        data.matches = Arc::new(Vec::new());
        data.match_count = 0;
        data.selection_index = 0;
        let wake_guard = self
            .search_wakeup
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if abort_in_progress {
            self.search_abort_version.fetch_add(1, Ordering::Relaxed);
        }
        self.search_version.fetch_add(1, Ordering::Release);
        self.search_wakeup.1.notify_one();
        drop(wake_guard);
    }

    pub(crate) fn update_query(&self, update: impl FnOnce(&mut String)) {
        let mut data = self.data();
        update(&mut data.query);
        self.invalidate_search(&mut data, true);
        drop(data);
        self.touch_ui();
    }

    pub(crate) fn delete_previous_segment(&self) {
        self.update_query(|query| {
            let mut new_query = query.trim_end_matches(['/', ' ']).to_string();
            if let Some(last_pos) = new_query.rfind(['/', ' ']) {
                new_query.truncate(last_pos + 1);
                *query = new_query;
            } else {
                query.clear();
            }
        });
    }

    pub(crate) fn clamp_selection(&self) {
        let mut data = self.data();
        let result_count = result_count(&data);
        if result_count > 0 && data.selection_index >= result_count {
            data.selection_index = result_count - 1;
            drop(data);
            self.touch_ui();
        }
    }

    pub(crate) fn move_selection(&self, delta: isize) {
        let mut data = self.data();
        let result_count = result_count(&data);
        let Some(next) = data.selection_index.checked_add_signed(delta) else {
            return;
        };
        if next < result_count && next != data.selection_index {
            data.selection_index = next;
            drop(data);
            self.touch_ui();
        }
    }

    pub(crate) fn selected_path(&self) -> Option<String> {
        let data = self.data();
        let result_count = result_count(&data);
        if data.selection_index >= result_count {
            return None;
        }
        let global_index = if !query_has_terms(&data.query) {
            data.selection_index
        } else {
            data.matches[data.selection_index].index
        };
        line_at(&data.chunks, global_index).map(str::to_owned)
    }

    pub(crate) fn clear_matches(&self, version: usize) {
        let mut data = self.data();
        if self.search_version.load(Ordering::SeqCst) != version {
            return;
        }
        data.matches = Arc::new(Vec::new());
        data.match_count = 0;
        data.selection_index = 0;
        drop(data);
        self.touch_ui();
    }

    pub(crate) fn publish_matches(&self, version: usize, matches: Vec<MatchedPath>, count: usize) {
        let mut data = self.data();
        if self.search_version.load(Ordering::SeqCst) != version {
            return;
        }
        data.match_count = count;
        data.matches = Arc::new(matches);
        data.selection_index = 0;
        drop(data);
        self.touch_ui();
    }

    pub(crate) fn append_chunk(&self, chunk: Vec<String>, repaint: bool) {
        if chunk.is_empty() {
            return;
        }

        let prepared_chunk = prepare_chunk(chunk);
        let mut data = self.data();
        data.loaded_len = data.loaded_len.saturating_add(prepared_chunk.len());
        data.total_len = data.total_len.max(data.loaded_len);
        data.chunks.push(prepared_chunk);
        if query_has_terms(&data.query) {
            self.invalidate_search(&mut data, false);
        }
        drop(data);
        if repaint {
            self.touch_ui();
        }
    }

    pub(crate) fn replace_chunks(&self, raw_chunks: Vec<Arc<Vec<String>>>) {
        let total_len = raw_chunks.iter().map(|chunk| chunk.len()).sum();
        let prepared_chunks = prepare_chunks(raw_chunks);
        let mut data = self.data();
        let old_chunks = std::mem::replace(&mut data.chunks, prepared_chunks);
        data.total_len = total_len;
        data.loaded_len = total_len;
        data.selection_index = 0;
        self.source_version.fetch_add(1, Ordering::SeqCst);
        if query_has_terms(&data.query) {
            self.invalidate_search(&mut data, true);
        }
        drop(data);
        self.touch_ui();
        drop(old_chunks);
    }

    pub(crate) fn reset_chunks(&self) {
        let mut data = self.data();
        let old_chunks = std::mem::take(&mut data.chunks);
        data.total_len = 0;
        data.loaded_len = 0;
        data.selection_index = 0;
        self.source_version.fetch_add(1, Ordering::SeqCst);
        if query_has_terms(&data.query) {
            self.invalidate_search(&mut data, true);
        }
        drop(data);
        self.touch_ui();
        drop(old_chunks);
    }
}

fn prepare_chunks(raw_chunks: Vec<Arc<Vec<String>>>) -> Chunks {
    raw_chunks
        .into_par_iter()
        .map(|chunk| {
            let paths =
                Arc::try_unwrap(chunk).unwrap_or_else(|chunk| chunk.iter().cloned().collect());
            prepare_chunk(paths)
        })
        .collect()
}

fn prepare_chunk(chunk: Vec<String>) -> Arc<Vec<SourcePath>> {
    Arc::new(chunk.into_iter().map(SourcePath::new).collect())
}

fn result_count(data: &StateData) -> usize {
    if !query_has_terms(&data.query) {
        data.loaded_len
    } else {
        data.matches.len()
    }
}

fn query_has_terms(query: &str) -> bool {
    query.split_whitespace().next().is_some()
}

fn line_at(chunks: &[Arc<Vec<SourcePath>>], global_index: usize) -> Option<&str> {
    let mut base = 0usize;
    for chunk in chunks {
        let next = base.saturating_add(chunk.len());
        if global_index < next {
            return chunk.get(global_index - base).map(SourcePath::path);
        }
        base = next;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delete_previous_segment_handles_path_and_space_separators() {
        let state = State::new(Vec::new(), 0, 0);

        state.update_query(|query| query.push_str("/home/lewis/projects"));
        state.delete_previous_segment();
        assert_eq!(state.view_snapshot().query, "/home/lewis/");

        state.update_query(|query| query.push_str("search term"));
        state.delete_previous_segment();
        assert_eq!(state.view_snapshot().query, "/home/lewis/search ");
    }

    #[test]
    fn source_changes_invalidate_matches_before_replacing_paths() {
        let state = State::new(vec![Arc::new(vec!["old".to_string()])], 1, 1);
        state.update_query(|query| query.push_str("old"));
        let version = state.search_version();
        state.publish_matches(
            version,
            vec![MatchedPath {
                index: 0,
                indices: Vec::new(),
            }],
            1,
        );

        state.replace_chunks(vec![Arc::new(vec!["new".to_string()])]);

        let snapshot = state.view_snapshot();
        assert!(snapshot.matches.is_empty());
        assert_eq!(snapshot.match_count, 0);
        assert!(state.selected_path().is_none());
    }

    #[test]
    fn stale_searches_cannot_publish_results() {
        let state = State::new(Vec::new(), 0, 0);
        let stale_version = state.search_version();
        state.update_query(|query| query.push_str("new query"));

        state.publish_matches(
            stale_version,
            vec![MatchedPath {
                index: 0,
                indices: Vec::new(),
            }],
            1,
        );

        assert!(state.view_snapshot().matches.is_empty());
    }

    #[test]
    fn whitespace_only_queries_keep_the_unfiltered_source_visible() {
        let state = State::new(vec![Arc::new(vec!["path".to_string()])], 1, 1);
        state.update_query(|query| query.push_str("   "));

        let snapshot = state.view_snapshot();
        assert!(!snapshot.is_searching());
        assert_eq!(state.selected_path().as_deref(), Some("path"));
    }
}
