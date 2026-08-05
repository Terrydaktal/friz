use std::io;

use frizbee::MatchIndices;
use tikv_jemallocator::Jemalloc;

#[global_allocator]
static GLOBAL: Jemalloc = Jemalloc;

pub(crate) const CHUNK_SIZE: usize = 20_000;
pub(crate) const FIRST_LIVE_CHUNK_SIZE: usize = 1_000;
pub(crate) const SEARCH_RESULT_LIMIT: usize = 256;
pub(crate) const SEARCH_ABORT_CHECK_INTERVAL: usize = 256;
pub(crate) const UNEARTH_INDEX_SNAPSHOT_MAGIC: &[u8; 8] = b"UNRTHS01";
pub(crate) const UNEARTH_SNAPSHOT_PREVIEW_SIZE: usize = 128;

mod app;
mod config;
mod display;
mod ranking;
mod search;
mod source;
mod state;
mod ui;

#[cfg(test)]
mod tests;

pub fn run() -> io::Result<()> {
    app::run()
}
