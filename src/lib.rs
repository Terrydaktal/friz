use std::io;

use tikv_jemallocator::Jemalloc;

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
