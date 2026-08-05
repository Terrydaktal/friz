use std::fs::File;
use std::io::{self, BufRead, BufReader, BufWriter};
use std::os::unix::io::AsRawFd;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use crossterm::{
    cursor, event,
    event::{Event, KeyCode, KeyEvent, KeyModifiers},
    execute, terminal,
    terminal::DisableLineWrap,
};

use crate::config;
use crate::search;
use crate::source;
use crate::source::line_at_global_index;
use crate::state::State;
use crate::ui;
use crate::CHUNK_SIZE;

pub(crate) fn run() -> io::Result<()> {
    let app_config = config::parse_args();

    let tty_in = File::open("/dev/tty")?;
    let tty_out_file = File::options().write(true).open("/dev/tty")?;
    let live_source = app_config
        .source_command
        .as_ref()
        .zip(app_config.source_refresh);
    let refresh_once_source = app_config
        .source_command
        .as_ref()
        .filter(|_| app_config.source_refresh_once);
    let optimized_unearth_source = app_config
        .source_command
        .as_deref()
        .and_then(source::detect_unearth_index_source);
    let initial_preview = optimized_unearth_source
        .as_ref()
        .and_then(source::unearth_snapshot_preview);
    let initial_total_len = initial_preview
        .as_ref()
        .map_or(0, |preview| preview.total_len);
    let initial_paths = initial_preview.map_or_else(Vec::new, |preview| preview.paths);
    let initial_loaded_len = initial_paths.len();
    let initial_chunks = if initial_paths.is_empty() {
        Vec::new()
    } else {
        vec![Arc::new(initial_paths)]
    };
    let input_source = if live_source.is_none()
        && refresh_once_source.is_none()
        && optimized_unearth_source.is_none()
    {
        Some(source::open_input_source(&app_config)?)
    } else {
        None
    };
    unsafe {
        libc::dup2(tty_in.as_raw_fd(), io::stdin().as_raw_fd());
    }

    let mut tty_out = BufWriter::with_capacity(8192, tty_out_file);

    let state = Arc::new(State {
        chunks: Mutex::new(initial_chunks),
        total_len: AtomicUsize::new(initial_total_len),
        loaded_len: AtomicUsize::new(initial_loaded_len),
        query: Mutex::new(String::new()),
        matches: Mutex::new(Arc::new(Vec::new())),
        match_count: AtomicUsize::new(0),
        selection_index: AtomicUsize::new(0),
        ui_version: AtomicUsize::new(1),
        query_version: AtomicUsize::new(0),
    });

    // 2. BACKGROUND READER (Hyper-Optimized Allocations)
    let state_reader = Arc::clone(&state);
    if let Some(source) = optimized_unearth_source {
        let refresh_interval = app_config.source_refresh;
        let refresh_once = app_config.source_refresh_once;
        thread::spawn(move || {
            source::run_optimized_source_refreshes(
                &source,
                &state_reader,
                refresh_once,
                refresh_interval,
            );
        });
    } else if let Some((command, refresh_interval)) = live_source {
        let command = command.clone();
        thread::spawn(move || {
            let _ = source::stream_first_source_command(&command, &state_reader);

            loop {
                thread::sleep(refresh_interval);
                if let Ok(new_chunks) = source::read_source_command(&command) {
                    source::replace_source_chunks(&state_reader, new_chunks);
                }
            }
        });
    } else if let Some(command) = refresh_once_source {
        let command = command.clone();
        thread::spawn(move || {
            let _ = source::stream_first_source_command(&command, &state_reader);
        });
    } else if let Some((input_source, source_child)) = input_source {
        thread::spawn(move || {
            let mut reader = BufReader::with_capacity(1024 * 1024, input_source);
            let mut source_child = source_child;
            let mut local_batch = Vec::with_capacity(CHUNK_SIZE);
            let mut line = String::new();

            while let Ok(bytes_read) = reader.read_line(&mut line) {
                if bytes_read == 0 {
                    break;
                }

                if line.ends_with('\n') {
                    line.pop();
                }
                if line.ends_with('\r') {
                    line.pop();
                }

                local_batch.push(line.clone());
                line.clear();

                if local_batch.len() >= CHUNK_SIZE {
                    source::publish_source_chunk(&state_reader, local_batch);
                    local_batch = Vec::with_capacity(CHUNK_SIZE);
                }
            }

            source::publish_source_chunk(&state_reader, local_batch);
            if let Some(mut child) = source_child.take() {
                let _ = child.wait();
            }
        });
    }

    search::spawn(Arc::clone(&state));

    // 4. TUI SETUP WITH ANCHOR FIX
    terminal::enable_raw_mode()?;
    execute!(tty_out, cursor::Hide, DisableLineWrap)?;

    let mut last_rendered_height = 0;
    let mut last_rendered_version = 0;

    // 5. EVENT LOOP
    loop {
        let version = {
            let total_results = {
                let q = state.query.lock().unwrap();
                if q.is_empty() {
                    state.loaded_len.load(Ordering::SeqCst)
                } else {
                    state.matches.lock().unwrap().len()
                }
            };
            let mut sel = state.selection_index.load(Ordering::SeqCst);
            if total_results > 0 && sel >= total_results {
                sel = total_results.saturating_sub(1);
                state.selection_index.store(sel, Ordering::SeqCst);
                state.ui_version.fetch_add(1, Ordering::SeqCst);
            }
            state.ui_version.load(Ordering::SeqCst)
        };

        if version != last_rendered_version {
            let (q, sel, matches, chunks, total_len, loaded_len) = {
                let q_val = state.query.lock().unwrap().clone();
                let matches_val = Arc::clone(&*state.matches.lock().unwrap());
                let chunks_val = state.chunks.lock().unwrap().clone();
                (
                    q_val,
                    state.selection_index.load(Ordering::SeqCst),
                    matches_val,
                    chunks_val,
                    state.total_len.load(Ordering::SeqCst),
                    state.loaded_len.load(Ordering::SeqCst),
                )
            };
            last_rendered_height = ui::render(
                &mut tty_out,
                &q,
                sel,
                &matches,
                &chunks,
                total_len,
                loaded_len,
                state.match_count.load(Ordering::SeqCst),
                last_rendered_height,
                &app_config,
            )?;
            last_rendered_version = version;
        }

        if event::poll(Duration::from_millis(5))? {
            loop {
                if let Event::Key(KeyEvent {
                    code, modifiers, ..
                }) = event::read()?
                {
                    match (code, modifiers) {
                        (KeyCode::Esc, _) | (KeyCode::Char('c'), KeyModifiers::CONTROL) => {
                            ui::cleanup(&mut tty_out, last_rendered_height)?;
                            return Ok(());
                        }
                        (KeyCode::Enter, _) => {
                            let (q, matches, chunks) = {
                                (
                                    state.query.lock().unwrap().clone(),
                                    Arc::clone(&*state.matches.lock().unwrap()),
                                    state.chunks.lock().unwrap().clone(),
                                )
                            };
                            let total_results = if q.is_empty() {
                                state.loaded_len.load(Ordering::SeqCst)
                            } else {
                                matches.len()
                            };
                            let sel = state.selection_index.load(Ordering::SeqCst);

                            if total_results > 0 && sel < total_results {
                                let global_idx = if q.is_empty() {
                                    sel
                                } else {
                                    matches[sel].index as usize
                                };
                                let Some(selected) =
                                    line_at_global_index(&chunks, global_idx).map(str::to_string)
                                else {
                                    continue;
                                };

                                ui::cleanup(&mut tty_out, last_rendered_height)?;
                                println!("{}", selected);
                                return Ok(());
                            }
                        }
                        (KeyCode::Up, _) | (KeyCode::Char('p'), KeyModifiers::CONTROL) => {
                            let total_results = {
                                let q = state.query.lock().unwrap();
                                if q.is_empty() {
                                    state.loaded_len.load(Ordering::SeqCst)
                                } else {
                                    state.matches.lock().unwrap().len()
                                }
                            };
                            let sel = state.selection_index.load(Ordering::SeqCst);
                            if app_config.reverse {
                                if sel > 0 {
                                    state.selection_index.store(sel - 1, Ordering::SeqCst);
                                    state.ui_version.fetch_add(1, Ordering::SeqCst);
                                }
                            } else {
                                if sel + 1 < total_results {
                                    state.selection_index.store(sel + 1, Ordering::SeqCst);
                                    state.ui_version.fetch_add(1, Ordering::SeqCst);
                                }
                            }
                        }
                        (KeyCode::Down, _) | (KeyCode::Char('n'), KeyModifiers::CONTROL) => {
                            let total_results = {
                                let q = state.query.lock().unwrap();
                                if q.is_empty() {
                                    state.loaded_len.load(Ordering::SeqCst)
                                } else {
                                    state.matches.lock().unwrap().len()
                                }
                            };
                            let sel = state.selection_index.load(Ordering::SeqCst);
                            if app_config.reverse {
                                if sel + 1 < total_results {
                                    state.selection_index.store(sel + 1, Ordering::SeqCst);
                                    state.ui_version.fetch_add(1, Ordering::SeqCst);
                                }
                            } else {
                                if sel > 0 {
                                    state.selection_index.store(sel - 1, Ordering::SeqCst);
                                    state.ui_version.fetch_add(1, Ordering::SeqCst);
                                }
                            }
                        }
                        (KeyCode::Backspace, KeyModifiers::CONTROL)
                        | (KeyCode::Backspace, KeyModifiers::ALT)
                        | (KeyCode::Char('w'), KeyModifiers::CONTROL)
                        | (KeyCode::Char('h'), KeyModifiers::CONTROL) => {
                            let mut q = state.query.lock().unwrap();
                            let mut new_query = q
                                .trim_end_matches(|c: char| c == '/' || c == ' ')
                                .to_string();
                            if let Some(last_pos) = new_query.rfind(|c: char| c == '/' || c == ' ')
                            {
                                new_query.truncate(last_pos + 1);
                                *q = new_query;
                            } else {
                                q.clear();
                            }
                            state.query_version.fetch_add(1, Ordering::SeqCst);
                            state.ui_version.fetch_add(1, Ordering::SeqCst);
                        }
                        (KeyCode::Backspace, _) => {
                            let mut q = state.query.lock().unwrap();
                            q.pop();
                            state.query_version.fetch_add(1, Ordering::SeqCst);
                            state.ui_version.fetch_add(1, Ordering::SeqCst);
                        }
                        (KeyCode::Char(c), m)
                            if !m.contains(KeyModifiers::CONTROL)
                                && !m.contains(KeyModifiers::ALT) =>
                        {
                            let mut q = state.query.lock().unwrap();
                            q.push(c);
                            state.query_version.fetch_add(1, Ordering::SeqCst);
                            state.ui_version.fetch_add(1, Ordering::SeqCst);
                        }
                        _ => {}
                    }
                }
                if !event::poll(Duration::from_millis(0))? {
                    break;
                }
            }
        }
    }
}
