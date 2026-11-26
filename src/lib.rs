use std::io;

#[cfg(feature = "jemalloc")]
use tikv_jemallocator::Jemalloc;

#[cfg(feature = "jemalloc")]
#[global_allocator]
static GLOBAL: Jemalloc = Jemalloc;

mod app;
mod config;
mod search;
mod source;
mod state;
mod ui;

pub fn run() -> io::Result<()> {
    app::run()
}
