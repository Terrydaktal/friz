use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Mutex};

use crate::MatchIndices;

pub(crate) struct State {
    pub(crate) chunks: Mutex<Vec<Arc<Vec<String>>>>,
    pub(crate) total_len: AtomicUsize,
    pub(crate) loaded_len: AtomicUsize,
    pub(crate) query: Mutex<String>,
    pub(crate) matches: Mutex<Arc<Vec<MatchIndices>>>,
    pub(crate) match_count: AtomicUsize,
    pub(crate) selection_index: AtomicUsize,
    pub(crate) ui_version: AtomicUsize,
    pub(crate) query_version: AtomicUsize,
}
