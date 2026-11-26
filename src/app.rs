use std::fs::File;
use std::io::{self, BufWriter};
use std::os::unix::io::AsRawFd;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyModifiers};

use crate::config;
use crate::search;
use crate::source;
use crate::state::State;
use crate::ui;

pub(crate) fn run() -> io::Result<()> {
    let mut app_config = config::parse_args();
    if app_config.live_only {
        source::force_unearth_live_command(&mut app_config.source_command);
    }

    let tty_in = File::open("/dev/tty")?;
    let tty_out_file = File::options().write(true).open("/dev/tty")?;
    let live_source = if app_config.source_refresh_once {
        None
    } else {
        app_config
            .source_command
            .as_ref()
            .zip(app_config.source_refresh)
    };
    let refresh_once_source = app_config
        .source_command
        .as_ref()
        .filter(|_| app_config.source_refresh_once);
    let optimized_unearth_source = app_config
        .source_command
        .as_deref()
        .and_then(source::detect_unearth_index_source);
    let initial_snapshot = optimized_unearth_source
        .as_ref()
        .and_then(source::unearth_snapshot);
    let (initial_chunks, initial_total_len, initial_loaded_len) = initial_snapshot.map_or_else(
        || (Vec::new(), 0, 0),
        |snapshot| {
            let loaded_len = snapshot.total_len;
            (snapshot.chunks, snapshot.total_len, loaded_len)
        },
    );
    let input_source = if live_source.is_none()
        && refresh_once_source.is_none()
        && optimized_unearth_source.is_none()
    {
        Some(source::open_input_source(&app_config)?)
    } else {
        None
    };
    if unsafe { libc::dup2(tty_in.as_raw_fd(), io::stdin().as_raw_fd()) } < 0 {
        return Err(io::Error::last_os_error());
    }

    let state = Arc::new(State::new(
        initial_chunks,
        initial_total_len,
        initial_loaded_len,
    ));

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
            let _ = source::stream_input(input_source, source_child, &state_reader);
        });
    }

    search::spawn(Arc::clone(&state), app_config.highlight_match);

    let tty_out = BufWriter::with_capacity(8192, tty_out_file);
    let mut terminal = ui::TerminalSession::start(tty_out)?;
    let mut last_rendered_version = 0;

    loop {
        state.clamp_selection();
        let version = state.ui_version();

        if version != last_rendered_version {
            let snapshot = state.view_snapshot();
            terminal.render(&snapshot, &app_config)?;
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
                            terminal.restore()?;
                            return Ok(());
                        }
                        (KeyCode::Enter, _) => {
                            if let Some(selected) = state.selected_path() {
                                terminal.restore()?;
                                println!("{}", selected);
                                return Ok(());
                            }
                        }
                        (KeyCode::Up, _) | (KeyCode::Char('p'), KeyModifiers::CONTROL) => {
                            let delta = if app_config.reverse { -1 } else { 1 };
                            state.move_selection(delta);
                        }
                        (KeyCode::Down, _) | (KeyCode::Char('n'), KeyModifiers::CONTROL) => {
                            let delta = if app_config.reverse { 1 } else { -1 };
                            state.move_selection(delta);
                        }
                        (KeyCode::Backspace, KeyModifiers::CONTROL)
                        | (KeyCode::Backspace, KeyModifiers::ALT)
                        | (KeyCode::Char('w'), KeyModifiers::CONTROL)
                        | (KeyCode::Char('h'), KeyModifiers::CONTROL) => {
                            state.delete_previous_segment();
                        }
                        (KeyCode::Backspace, _) => {
                            state.update_query(|query| {
                                query.pop();
                            });
                        }
                        (KeyCode::Char(c), m)
                            if !m.contains(KeyModifiers::CONTROL)
                                && !m.contains(KeyModifiers::ALT) =>
                        {
                            state.update_query(|query| query.push(c));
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
