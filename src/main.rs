use rayon::prelude::*;
use rusqlite::{params, Connection};
use std::fs::File;
use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::{AsRawFd, FromRawFd};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use crossterm::{
    cursor,
    event::{self, Event, KeyCode, KeyEvent, KeyModifiers},
    execute, queue,
    style::{self, Color},
    terminal::{self, ClearType, DisableLineWrap, EnableLineWrap},
};
use frizbee::MatchIndices;
use fuzzy_rank::path::bulk;
use tikv_jemallocator::Jemalloc;

#[global_allocator]
static GLOBAL: Jemalloc = Jemalloc;

const CHUNK_SIZE: usize = 20_000;
const FIRST_LIVE_CHUNK_SIZE: usize = 1_000;
const INDEX_SNAPSHOT_MAGIC: &[u8; 8] = b"UNRTHS01";
const INDEX_SNAPSHOT_PREVIEW_SIZE: usize = 128;

#[derive(Clone)]
struct LsColors {
    patterns: Vec<(String, String)>,
    directory: String,
    symlink: String,
    executable: String,
}

// 1. CLI ARGUMENT PARSER
#[derive(Clone)]
struct AppConfig {
    height_percent: Option<f32>,
    reverse: bool,
    header: Option<String>,
    hyperlinks: bool,
    highlight_match: bool,
    ls_colors: LsColors,
    source_command: Option<Vec<String>>,
    source_refresh: Option<Duration>,
    source_refresh_once: bool,
}

fn parse_args() -> AppConfig {
    let mut config = AppConfig {
        height_percent: None,
        reverse: false,
        header: None,
        hyperlinks: false,
        highlight_match: false,
        ls_colors: parse_ls_colors(),
        source_command: None,
        source_refresh: None,
        source_refresh_once: false,
    };
    let mut args = std::env::args().skip(1);

    while let Some(arg) = args.next() {
        if arg == "--reverse" {
            config.reverse = true;
        } else if arg.starts_with("--height=") {
            if let Some(val) = arg.strip_prefix("--height=") {
                if let Ok(pct) = val.trim_end_matches('%').parse::<f32>() {
                    config.height_percent = Some(pct / 100.0);
                }
            }
        } else if arg == "--height" {
            if let Some(val) = args.next() {
                if let Ok(pct) = val.trim_end_matches('%').parse::<f32>() {
                    config.height_percent = Some(pct / 100.0);
                }
            }
        } else if arg.starts_with("--header=") {
            config.header = Some(arg.strip_prefix("--header=").unwrap().to_string());
        } else if arg == "--hyperlink" {
            config.hyperlinks = true;
        } else if arg == "--highlight-match" || arg == "--match-red" {
            config.highlight_match = true;
        } else if arg == "--live-source" {
            config.source_refresh = Some(Duration::from_millis(5000));
        } else if arg == "--refresh-source-once" {
            config.source_refresh_once = true;
        } else if arg == "--source-refresh-ms" {
            if let Some(val) = args.next() {
                if let Ok(ms) = val.parse::<u64>() {
                    config.source_refresh = Some(Duration::from_millis(ms.max(50)));
                }
            }
        } else if arg.starts_with("--source-refresh-ms=") {
            if let Some(val) = arg.strip_prefix("--source-refresh-ms=") {
                if let Ok(ms) = val.parse::<u64>() {
                    config.source_refresh = Some(Duration::from_millis(ms.max(50)));
                }
            }
        } else if arg == "--source" {
            let rest: Vec<String> = args.collect();
            if !rest.is_empty() {
                config.source_command = Some(rest);
            }
            break;
        }
    }
    config
}

fn open_input_source(config: &AppConfig) -> io::Result<(Box<dyn Read + Send>, Option<Child>)> {
    if let Some(command) = &config.source_command {
        let mut child = Command::new(&command[0])
            .args(&command[1..])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("source command did not provide stdout"))?;
        return Ok((Box::new(stdout), Some(child)));
    }

    let piped_stdin_fd = unsafe { libc::dup(io::stdin().as_raw_fd()) };
    if piped_stdin_fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let piped_file = unsafe { File::from_raw_fd(piped_stdin_fd) };
    Ok((Box::new(piped_file), None))
}

fn read_source_command(command: &[String]) -> io::Result<Vec<Arc<Vec<String>>>> {
    let mut child = Command::new(&command[0])
        .args(&command[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("source command did not provide stdout"))?;
    let mut reader = BufReader::with_capacity(1024 * 1024, stdout);
    let mut chunks = Vec::new();
    let mut local_batch = Vec::with_capacity(CHUNK_SIZE);
    let mut line = String::new();

    loop {
        line.clear();
        let bytes_read = reader.read_line(&mut line)?;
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
        if local_batch.len() >= CHUNK_SIZE {
            chunks.push(Arc::new(local_batch));
            local_batch = Vec::with_capacity(CHUNK_SIZE);
        }
    }
    if !local_batch.is_empty() {
        chunks.push(Arc::new(local_batch));
    }
    let _ = child.wait();
    Ok(chunks)
}

fn publish_source_chunk_with_repaint(state: &State, chunk: Vec<String>, repaint: bool) {
    let chunk_len = chunk.len();
    if chunk_len == 0 {
        return;
    }

    {
        let mut chunks = state.chunks.lock().unwrap();
        chunks.push(Arc::new(chunk));
    }
    let loaded_len = state.loaded_len.fetch_add(chunk_len, Ordering::SeqCst) + chunk_len;
    state.total_len.fetch_max(loaded_len, Ordering::SeqCst);

    if !state.query.lock().unwrap().is_empty() {
        state.query_version.fetch_add(1, Ordering::SeqCst);
    }
    if repaint {
        state.ui_version.fetch_add(1, Ordering::SeqCst);
    }
}

fn publish_source_chunk(state: &State, chunk: Vec<String>) {
    publish_source_chunk_with_repaint(state, chunk, true);
}

fn replace_source_chunks(state: &State, chunks: Vec<Arc<Vec<String>>>) {
    let total_len: usize = chunks.iter().map(|chunk| chunk.len()).sum();
    {
        let mut state_chunks = state.chunks.lock().unwrap();
        *state_chunks = chunks;
    }
    state.total_len.store(total_len, Ordering::SeqCst);
    state.loaded_len.store(total_len, Ordering::SeqCst);
    state.selection_index.store(0, Ordering::SeqCst);
    if !state.query.lock().unwrap().is_empty() {
        state.query_version.fetch_add(1, Ordering::SeqCst);
    }
    state.ui_version.fetch_add(1, Ordering::SeqCst);
}

fn stream_first_source_command(command: &[String], state: &State) -> io::Result<()> {
    let mut child = Command::new(&command[0])
        .args(&command[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("source command did not provide stdout"))?;
    let mut reader = BufReader::with_capacity(1024 * 1024, stdout);
    let mut local_batch = Vec::with_capacity(FIRST_LIVE_CHUNK_SIZE);
    let mut line = String::new();

    {
        let mut chunks = state.chunks.lock().unwrap();
        chunks.clear();
    }
    state.total_len.store(0, Ordering::SeqCst);
    state.loaded_len.store(0, Ordering::SeqCst);
    state.selection_index.store(0, Ordering::SeqCst);
    state.ui_version.fetch_add(1, Ordering::SeqCst);

    loop {
        line.clear();
        let bytes_read = reader.read_line(&mut line)?;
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
        if local_batch.len() >= FIRST_LIVE_CHUNK_SIZE {
            publish_source_chunk(state, local_batch);
            local_batch = Vec::with_capacity(FIRST_LIVE_CHUNK_SIZE);
        }
    }
    publish_source_chunk(state, local_batch);
    let _ = child.wait();
    Ok(())
}

#[derive(Clone)]
struct UnearthIndexSource {
    normalized_root: String,
    hidden: bool,
    dirs_only: bool,
    files_only: bool,
    command_key: Vec<String>,
}

fn is_flag_with_value(arg: &str) -> bool {
    matches!(
        arg,
        "--color" | "--source-refresh-ms" | "--height" | "--header"
    )
}

fn detect_unearth_index_source(command: &[String]) -> Option<UnearthIndexSource> {
    let exe = Path::new(command.first()?);
    let exe_name = exe.file_name()?.to_string_lossy();
    if exe_name != "unearth" {
        return None;
    }
    if !command.iter().any(|arg| arg == "--index") {
        return None;
    }

    let mut hidden = false;
    let mut dirs_only = false;
    let mut files_only = false;
    let mut positionals = Vec::new();
    let mut skip_next = false;

    for arg in command.iter().skip(1) {
        if skip_next {
            skip_next = false;
            continue;
        }
        if is_flag_with_value(arg) {
            skip_next = true;
            continue;
        }
        if arg == "-H" || arg == "--hidden" {
            hidden = true;
        } else if arg == "-d" {
            dirs_only = true;
        } else if arg == "-f" {
            files_only = true;
        } else if arg.starts_with("--color=") || arg.starts_with("--source-refresh-ms=") {
            continue;
        } else if arg.starts_with('-') {
            continue;
        } else {
            positionals.push(arg.clone());
        }
    }

    if positionals.first().map(String::as_str) != Some("*") {
        return None;
    }
    let root = positionals
        .get(1)
        .cloned()
        .unwrap_or_else(|| ".".to_string());
    let normalized_root = normalize_index_root(&root).ok()?;
    Some(UnearthIndexSource {
        normalized_root,
        hidden,
        dirs_only,
        files_only,
        command_key: command.to_vec(),
    })
}

fn unearth_index_db_path() -> io::Result<PathBuf> {
    if let Ok(dir) = std::env::var("XDG_CACHE_HOME") {
        return Ok(PathBuf::from(dir)
            .join("unearth")
            .join("index")
            .join("unearth.db"));
    }
    let home = std::env::var("HOME").map_err(io::Error::other)?;
    Ok(PathBuf::from(home)
        .join(".cache")
        .join("unearth")
        .join("index")
        .join("unearth.db"))
}

fn unearth_index_snapshot_path(root: &str) -> io::Result<PathBuf> {
    let root_hash = root.bytes().fold(0xcbf29ce484222325, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3)
    });
    let file_name = format!("{root_hash:016x}.snapshot");
    Ok(unearth_index_db_path()?
        .parent()
        .ok_or_else(|| io::Error::other("invalid unearth index path"))?
        .join(file_name))
}

struct UnearthSnapshotReader {
    reader: BufReader<File>,
    remaining_records: u64,
    dirs_only: bool,
    files_only: bool,
    total_len: usize,
}

impl UnearthSnapshotReader {
    fn next_path(&mut self) -> io::Result<Option<String>> {
        while self.remaining_records > 0 {
            let mut kind = [0u8; 1];
            self.reader.read_exact(&mut kind)?;
            let mut len = [0u8; 4];
            self.reader.read_exact(&mut len)?;
            let path_len = u32::from_le_bytes(len) as usize;
            if path_len > 16 * 1024 * 1024 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "unearth snapshot path is unreasonably large",
                ));
            }
            let mut bytes = vec![0u8; path_len];
            self.reader.read_exact(&mut bytes)?;
            self.remaining_records -= 1;

            let selected = if self.dirs_only {
                kind[0] == 1
            } else if self.files_only {
                kind[0] == 0
            } else {
                true
            };
            if selected {
                return String::from_utf8(bytes)
                    .map(Some)
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e));
            }
        }
        Ok(None)
    }
}

fn read_u64(reader: &mut impl Read) -> io::Result<u64> {
    let mut value = [0u8; 8];
    reader.read_exact(&mut value)?;
    Ok(u64::from_le_bytes(value))
}

fn open_unearth_snapshot(
    source: &UnearthIndexSource,
) -> io::Result<(UnearthSnapshotReader, Vec<String>)> {
    if !source.hidden {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "snapshots currently contain hidden paths",
        ));
    }

    let file = File::open(unearth_index_snapshot_path(&source.normalized_root)?)?;
    let mut reader = BufReader::with_capacity(1024 * 1024, file);
    let mut magic = [0u8; 8];
    reader.read_exact(&mut magic)?;
    if &magic != INDEX_SNAPSHOT_MAGIC {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unsupported unearth snapshot version",
        ));
    }

    let mut root_len = [0u8; 4];
    reader.read_exact(&mut root_len)?;
    let root_len = u32::from_le_bytes(root_len) as usize;
    if root_len > 1024 * 1024 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unearth snapshot root is unreasonably large",
        ));
    }
    let mut root = vec![0u8; root_len];
    reader.read_exact(&mut root)?;
    if root != source.normalized_root.as_bytes() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unearth snapshot root does not match the requested root",
        ));
    }

    let all_count = read_u64(&mut reader)?;
    let file_count = read_u64(&mut reader)?;
    let dir_count = read_u64(&mut reader)?;
    let selected_count = if source.dirs_only {
        dir_count
    } else if source.files_only {
        file_count
    } else {
        all_count
    };
    let total_len = usize::try_from(selected_count).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "unearth snapshot is too large for this platform",
        )
    })?;
    let mut snapshot = UnearthSnapshotReader {
        reader,
        remaining_records: all_count,
        dirs_only: source.dirs_only,
        files_only: source.files_only,
        total_len,
    };
    let mut preview = Vec::with_capacity(INDEX_SNAPSHOT_PREVIEW_SIZE.min(total_len));
    while preview.len() < INDEX_SNAPSHOT_PREVIEW_SIZE {
        let Some(path) = snapshot.next_path()? else {
            break;
        };
        preview.push(path);
    }
    Ok((snapshot, preview))
}

fn normalize_index_root(raw: &str) -> io::Result<String> {
    let expanded = if let Some(rest) = raw.strip_prefix("~/") {
        let home = std::env::var("HOME").map_err(io::Error::other)?;
        PathBuf::from(home).join(rest)
    } else {
        PathBuf::from(raw)
    };
    let path = std::fs::canonicalize(expanded)?;
    let mut out = path.to_string_lossy().to_string();
    while out.len() > 1 && out.ends_with('/') {
        out.pop();
    }
    Ok(out)
}

fn index_path_prefix(path: &str) -> String {
    if path == "/" {
        "/".to_string()
    } else {
        format!("{}/", path.trim_end_matches('/'))
    }
}

fn root_index_excluded(root: &str, path: &str) -> bool {
    root == "/"
        && ["/proc", "/sys", "/dev", "/run"]
            .iter()
            .any(|prefix| path == *prefix || path.starts_with(&format!("{}/", prefix)))
}

fn hidden_component(path: &str) -> bool {
    path.split('/')
        .any(|part| part.len() > 1 && part.starts_with('.'))
}

fn read_unearth_index_direct(source: &UnearthIndexSource) -> io::Result<Vec<Arc<Vec<String>>>> {
    let root = source.normalized_root.clone();
    let root_prefix = index_path_prefix(&root);
    let root_prefix_end = format!("{}0", root_prefix.trim_end_matches('/'));
    let conn = Connection::open(unearth_index_db_path()?).map_err(io::Error::other)?;
    let kind_filter = if source.dirs_only {
        " AND e.kind = 1"
    } else if source.files_only {
        " AND e.kind = 0"
    } else {
        ""
    };
    let query = format!(
        "SELECT d.path, s.value, e.kind
         FROM dirs d INDEXED BY idx_dirs_path
         CROSS JOIN entries e INDEXED BY idx_entries_dir ON e.dir_id = d.id
         JOIN strings s ON e.name_id = s.id
         WHERE (d.path = ?1 OR (d.path >= ?2 AND d.path < ?3)){kind_filter}"
    );
    let mut stmt = conn.prepare(&query).map_err(io::Error::other)?;
    let mut rows = stmt
        .query(params![root, root_prefix, root_prefix_end])
        .map_err(io::Error::other)?;

    let mut chunks = Vec::new();
    let mut batch = Vec::with_capacity(CHUNK_SIZE);
    while let Some(row) = rows.next().map_err(io::Error::other)? {
        let dir_path: String = row.get(0).map_err(io::Error::other)?;
        let name: String = row.get(1).map_err(io::Error::other)?;
        let kind: i64 = row.get(2).map_err(io::Error::other)?;
        let is_dir = kind == 1;
        if source.dirs_only && !is_dir {
            continue;
        }
        if source.files_only && is_dir {
            continue;
        }
        let mut path = if dir_path == "/" {
            format!("/{}", name)
        } else {
            format!("{}/{}", dir_path, name)
        };
        if is_dir {
            path.push('/');
        }
        if root_index_excluded(&root, &path) {
            continue;
        }
        if !source.hidden && hidden_component(&path) {
            continue;
        }
        batch.push(path);
        if batch.len() >= CHUNK_SIZE {
            chunks.push(Arc::new(batch));
            batch = Vec::with_capacity(CHUNK_SIZE);
        }
    }
    if !batch.is_empty() {
        chunks.push(Arc::new(batch));
    }
    Ok(chunks)
}

fn plain_unearth_command(source: &UnearthIndexSource) -> Vec<String> {
    source
        .command_key
        .iter()
        .filter(|arg| arg.as_str() != "--index")
        .cloned()
        .collect()
}

fn refresh_source_with_plain_unearth(
    source: &UnearthIndexSource,
) -> io::Result<Vec<Arc<Vec<String>>>> {
    let command = plain_unearth_command(source);
    read_source_command(&command)
}

fn stream_unearth_snapshot(mut snapshot: UnearthSnapshotReader, state: &State) -> io::Result<()> {
    let mut batch = Vec::with_capacity(CHUNK_SIZE);
    while let Some(path) = snapshot.next_path()? {
        batch.push(path);
        if batch.len() >= CHUNK_SIZE {
            publish_source_chunk_with_repaint(state, batch, false);
            batch = Vec::with_capacity(CHUNK_SIZE);
        }
    }
    publish_source_chunk_with_repaint(state, batch, false);
    Ok(())
}

fn run_optimized_source_refreshes(
    source: &UnearthIndexSource,
    state: &State,
    refresh_once: bool,
    refresh_interval: Option<Duration>,
) {
    if refresh_once || refresh_interval.is_some() {
        if let Ok(new_chunks) = refresh_source_with_plain_unearth(source) {
            replace_source_chunks(state, new_chunks);
        }
    }

    while let Some(interval) = refresh_interval {
        thread::sleep(interval);
        if let Ok(new_chunks) = refresh_source_with_plain_unearth(source) {
            replace_source_chunks(state, new_chunks);
        }
    }
}

fn chunk_offsets(chunks: &[Arc<Vec<String>>]) -> Vec<usize> {
    let mut offsets = Vec::with_capacity(chunks.len());
    let mut next = 0usize;
    for chunk in chunks {
        offsets.push(next);
        next = next.saturating_add(chunk.len());
    }
    offsets
}

fn line_at_global_index(chunks: &[Arc<Vec<String>>], global_idx: usize) -> Option<&str> {
    let mut base = 0usize;
    for chunk in chunks {
        let next = base.saturating_add(chunk.len());
        if global_idx < next {
            return chunk.get(global_idx - base).map(String::as_str);
        }
        base = next;
    }
    None
}

struct State {
    chunks: Mutex<Vec<Arc<Vec<String>>>>,
    total_len: AtomicUsize,
    loaded_len: AtomicUsize,
    query: Mutex<String>,
    matches: Mutex<Arc<Vec<MatchIndices>>>,
    selection_index: AtomicUsize,
    ui_version: AtomicUsize,
    query_version: AtomicUsize,
}

fn main() -> io::Result<()> {
    let app_config = parse_args();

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
        .and_then(detect_unearth_index_source);
    let (optimized_snapshot, initial_chunks, initial_total_len, initial_loaded_len) =
        match optimized_unearth_source
            .as_ref()
            .and_then(|source| open_unearth_snapshot(source).ok())
        {
            Some((snapshot, preview)) => {
                let total_len = snapshot.total_len;
                let loaded_len = preview.len();
                let chunks = if preview.is_empty() {
                    Vec::new()
                } else {
                    vec![Arc::new(preview)]
                };
                (Some(snapshot), chunks, total_len, loaded_len)
            }
            None => (None, Vec::new(), 0, 0),
        };
    let input_source = if live_source.is_none()
        && refresh_once_source.is_none()
        && optimized_unearth_source.is_none()
    {
        Some(open_input_source(&app_config)?)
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
            let loaded_snapshot = match optimized_snapshot {
                Some(snapshot) => stream_unearth_snapshot(snapshot, &state_reader).is_ok(),
                None => false,
            };
            if !loaded_snapshot {
                if let Ok(chunks) = read_unearth_index_direct(&source) {
                    replace_source_chunks(&state_reader, chunks);
                }
            }
            run_optimized_source_refreshes(&source, &state_reader, refresh_once, refresh_interval);
        });
    } else if let Some((command, refresh_interval)) = live_source {
        let command = command.clone();
        thread::spawn(move || {
            let _ = stream_first_source_command(&command, &state_reader);

            loop {
                thread::sleep(refresh_interval);
                if let Ok(new_chunks) = read_source_command(&command) {
                    replace_source_chunks(&state_reader, new_chunks);
                }
            }
        });
    } else if let Some(command) = refresh_once_source {
        let command = command.clone();
        thread::spawn(move || {
            let _ = stream_first_source_command(&command, &state_reader);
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
                    publish_source_chunk(&state_reader, local_batch);
                    local_batch = Vec::with_capacity(CHUNK_SIZE);
                }
            }

            publish_source_chunk(&state_reader, local_batch);
            if let Some(mut child) = source_child.take() {
                let _ = child.wait();
            }
        });
    }

    // 3. BACKGROUND SEARCH (Atomic-Fast Aborts)
    let state_search = Arc::clone(&state);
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
                        state_search.selection_index.store(0, Ordering::SeqCst);
                        state_search.ui_version.fetch_add(1, Ordering::SeqCst);
                    }
                    continue;
                }

                let terms: Vec<String> =
                    query.split_whitespace().map(|s| s.to_lowercase()).collect();
                let state_search_par = Arc::clone(&state_search);

                let offsets = chunk_offsets(&chunks);

                let mut ranked_matches: Vec<(bulk::BulkPathMatch<'_>, MatchIndices)> = chunks
                    .par_iter()
                    .enumerate()
                    .filter_map(|(chunk_idx, chunk)| {
                        // ATOMIC ABORT: No more Mutex locking for every chunk!
                        if state_search_par.query_version.load(Ordering::Relaxed) != current_q_ver {
                            return None;
                        }

                        let mut processed = Vec::new();

                        for (item_idx, line) in chunk.iter().enumerate() {
                            if let Some(rank) = bulk::exact_match(line, &terms, 0.0) {
                                let line_lower = line.to_lowercase();
                                let mut indices = Vec::new();
                                for part in &terms {
                                    let mut search_start = 0;
                                    while let Some(pos) = line_lower[search_start..].find(part) {
                                        let actual_pos = search_start + pos;
                                        if line_lower.len() == line.len() {
                                            indices.extend(actual_pos..actual_pos + part.len());
                                        } else {
                                            indices.push(actual_pos);
                                        }
                                        search_start = actual_pos + part.len();
                                    }
                                }
                                indices.sort_unstable();
                                indices.dedup();

                                processed.push((
                                    rank,
                                    MatchIndices {
                                        index: offsets[chunk_idx].saturating_add(item_idx) as u32,
                                        score: 0,
                                        indices,
                                        exact: true,
                                    },
                                ));
                            }
                        }
                        Some(processed)
                    })
                    .flatten()
                    .collect();

                if state_search.query_version.load(Ordering::SeqCst) == current_q_ver {
                    ranked_matches.par_sort_unstable_by(
                        |(left_rank, left), (right_rank, right)| {
                            left_rank
                                .compare(right_rank)
                                .then_with(|| left.index.cmp(&right.index))
                        },
                    );
                    let new_matches = ranked_matches
                        .into_iter()
                        .map(|(_, matched)| matched)
                        .collect();
                    *state_search.matches.lock().unwrap() = Arc::new(new_matches);
                    state_search.selection_index.store(0, Ordering::SeqCst);
                    state_search.ui_version.fetch_add(1, Ordering::SeqCst);
                }
            }
        }
    });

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
            last_rendered_height = render(
                &mut tty_out,
                &q,
                sel,
                &matches,
                &chunks,
                total_len,
                loaded_len,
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
                            cleanup(&mut tty_out, last_rendered_height)?;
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

                                cleanup(&mut tty_out, last_rendered_height)?;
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

fn file_uri(path: &str) -> String {
    let absolute = if path.starts_with('/') {
        path.to_string()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path).to_string_lossy().into_owned())
            .unwrap_or_else(|_| path.to_string())
    };
    let mut uri = String::from("file://");
    for byte in absolute.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'-' | b'_' | b'.' | b'~') {
            uri.push(byte as char);
        } else {
            uri.push('%');
            uri.push(char::from_digit((byte >> 4) as u32, 16).unwrap());
            uri.push(char::from_digit((byte & 0x0f) as u32, 16).unwrap());
        }
    }
    uri
}

fn parse_ls_colors() -> LsColors {
    let mut colors = LsColors {
        patterns: Vec::new(),
        directory: "01;34".to_string(),
        symlink: "01;36".to_string(),
        executable: "01;32".to_string(),
    };
    if let Ok(spec) = std::env::var("LS_COLORS") {
        for entry in spec.split(':') {
            let Some((key, value)) = entry.split_once('=') else {
                continue;
            };
            if key.starts_with('*') {
                colors.patterns.push((key.to_string(), value.to_string()));
            } else {
                match key {
                    "di" => colors.directory = value.to_string(),
                    "ln" if value != "target" => colors.symlink = value.to_string(),
                    "ex" => colors.executable = value.to_string(),
                    _ => {}
                }
            }
        }
    }
    colors
}

fn ls_glob_matches(pattern: &str, text: &str) -> bool {
    if !pattern.contains('*') {
        return pattern == text;
    }
    let parts: Vec<&str> = pattern.split('*').collect();
    let mut cursor = 0usize;
    let anchored_start = !pattern.starts_with('*');
    let anchored_end = !pattern.ends_with('*');
    for (index, part) in parts.iter().enumerate() {
        if part.is_empty() {
            continue;
        }
        let Some(found) = text[cursor..].find(part) else {
            return false;
        };
        let start = cursor + found;
        if index == 0 && anchored_start && start != 0 {
            return false;
        }
        cursor = start + part.len();
    }
    if anchored_end {
        parts
            .iter()
            .rev()
            .find(|part| !part.is_empty())
            .is_some_and(|part| text.ends_with(part))
    } else {
        true
    }
}

fn ls_color_for_path(path: &str, colors: &LsColors) -> Option<String> {
    if path.ends_with('/') {
        return Some(colors.directory.clone());
    }
    let metadata = std::fs::symlink_metadata(path).ok();
    if metadata
        .as_ref()
        .is_some_and(|value| value.file_type().is_symlink())
    {
        return Some(colors.symlink.clone());
    }
    let basename = path.rsplit('/').next().unwrap_or(path);
    for (pattern, code) in &colors.patterns {
        if ls_glob_matches(pattern, basename) {
            return Some(code.clone());
        }
    }
    if metadata
        .as_ref()
        .is_some_and(|value| value.permissions().mode() & 0o111 != 0)
    {
        return Some(colors.executable.clone());
    }
    None
}

fn basename_start(path: &str) -> usize {
    path.trim_end_matches('/')
        .rfind('/')
        .map_or(0, |separator| separator + 1)
}

// 6. BI-DIRECTIONAL LAYOUT RENDERER
fn render<W: Write>(
    w: &mut W,
    query: &str,
    selection_index: usize,
    matches: &[MatchIndices],
    chunks: &[Arc<Vec<String>>],
    total_len: usize,
    loaded_len: usize,
    last_height: usize,
    config: &AppConfig,
) -> io::Result<usize> {
    let (_, term_height) = terminal::size()?;
    let max_display = if let Some(pct) = config.height_percent {
        (term_height as f32 * pct).round() as usize
    } else {
        (term_height as usize).saturating_sub(2).min(15)
    };

    let total_results = if query.is_empty() {
        loaded_len
    } else {
        matches.len()
    };
    let display_count = total_results.min(max_display);
    let query_terms: Vec<String> = query
        .split_whitespace()
        .filter(|part| !part.is_empty())
        .map(|part| part.to_lowercase())
        .collect();

    let header_lines = if config.header.is_some() { 1 } else { 0 };
    let vertical_span = display_count + 2 + header_lines; // +2 for Prompt and Info Line

    // Clear previous frame
    queue!(w, cursor::MoveToColumn(0))?;
    if last_height > 0 {
        queue!(w, cursor::MoveUp(last_height as u16))?;
    }
    queue!(w, terminal::Clear(ClearType::FromCursorDown))?;

    let draw_match = |w: &mut W, i: usize| -> io::Result<()> {
        let (global_idx, char_indices) = if query.is_empty() {
            (i, &[] as &[usize])
        } else {
            let m = &matches[i];
            (m.index as usize, m.indices.as_slice())
        };

        let Some(line) = line_at_global_index(chunks, global_idx) else {
            return Ok(());
        };
        let is_selected = i == selection_index;
        let has_basename_term = if query_terms.is_empty() {
            true
        } else {
            let line_lower = line.to_lowercase();
            let trimmed = line_lower.trim_end_matches('/');
            let tail = if trimmed.is_empty() {
                line_lower.as_str()
            } else {
                trimmed.rsplit('/').next().unwrap_or(trimmed)
            };
            query_terms.iter().any(|term| tail.contains(term.as_str()))
        };
        let base_color = if is_selected {
            Color::Rgb {
                r: 255,
                g: 255,
                b: 255,
            } // #ffffff
        } else if !has_basename_term {
            Color::Rgb {
                r: 107,
                g: 107,
                b: 107,
            } // #6b6b6b
        } else {
            Color::Rgb {
                r: 209,
                g: 209,
                b: 209,
            } // #d1d1d1
        };
        let ls_code = ls_color_for_path(line, &config.ls_colors);
        let leaf_start = basename_start(line);

        queue!(w, style::SetForegroundColor(base_color))?;
        if is_selected {
            queue!(w, style::SetAttribute(style::Attribute::Bold))?;
            write!(w, "> ")?;
        } else {
            write!(w, "  ")?;
        }

        if config.hyperlinks {
            write!(w, "\x1b]8;;{}\x1b\\", file_uri(line))?;
        }
        let mut leaf_started = leaf_start == 0;
        if leaf_started {
            if let Some(code) = ls_code.as_deref().filter(|code| !code.is_empty()) {
                write!(w, "\x1b[{}m", code)?;
            }
        }
        for (char_idx, c) in line.char_indices() {
            if !leaf_started && char_idx >= leaf_start {
                leaf_started = true;
                if let Some(code) = ls_code.as_deref().filter(|code| !code.is_empty()) {
                    write!(w, "\x1b[{}m", code)?;
                }
            }
            if config.highlight_match && char_indices.contains(&char_idx) {
                queue!(w, style::SetForegroundColor(Color::Red))?;
                write!(w, "{}", c)?;
                if leaf_started {
                    if let Some(code) = ls_code.as_deref().filter(|code| !code.is_empty()) {
                        write!(w, "\x1b[{}m", code)?;
                    } else {
                        queue!(w, style::SetForegroundColor(base_color))?;
                    }
                } else {
                    queue!(w, style::SetForegroundColor(base_color))?;
                }
            } else {
                write!(w, "{}", c)?;
            }
        }
        if config.hyperlinks {
            write!(w, "\x1b]8;;\x1b\\")?;
        }
        write!(w, "\r\n")?;
        queue!(w, style::SetAttribute(style::Attribute::Reset))?;
        queue!(w, style::ResetColor)?;
        Ok(())
    };

    let count_info = if query.is_empty() {
        format!("{0}/{0}", total_len)
    } else {
        format!("{}/{}", total_results, total_len)
    };
    let info_width: usize = 30; // Fixed width for the count + dashes
    let dash_count = info_width.saturating_sub(count_info.len());
    let dashes: String = "─".repeat(dash_count);

    if config.reverse {
        write!(w, "> {}\r\n", query)?;

        // Render Info Line (White count, Grey dashes)
        write!(w, "  ")?;
        queue!(w, style::SetForegroundColor(Color::White))?;
        write!(w, "{}", count_info)?;
        queue!(w, style::SetForegroundColor(Color::DarkGrey))?;
        write!(w, " {}\r\n", dashes)?;
        queue!(w, style::ResetColor)?;

        if let Some(header) = &config.header {
            queue!(w, style::SetForegroundColor(Color::Cyan))?;
            write!(w, "  {}\r\n", header)?;
            queue!(w, style::ResetColor)?;
        }

        let start = if selection_index >= display_count {
            selection_index - display_count + 1
        } else {
            0
        };
        let end = (start + display_count).min(total_results);
        for i in start..end {
            draw_match(w, i)?;
        }
    } else {
        let start = if selection_index >= display_count {
            selection_index - display_count + 1
        } else {
            0
        };
        let end = (start + display_count).min(total_results);

        for i in (start..end).rev() {
            draw_match(w, i)?;
        }

        if let Some(header) = &config.header {
            queue!(w, style::SetForegroundColor(Color::Cyan))?;
            write!(w, "  {}\r\n", header)?;
            queue!(w, style::ResetColor)?;
        }

        // Render Info Line (White count, Grey dashes)
        write!(w, "  ")?;
        queue!(w, style::SetForegroundColor(Color::White))?;
        write!(w, "{}", count_info)?;
        queue!(w, style::SetForegroundColor(Color::DarkGrey))?;
        write!(w, " {}\r\n", dashes)?;
        queue!(w, style::ResetColor)?;

        write!(w, "> {}", query)?;
    }

    w.flush()?;

    if config.reverse {
        Ok(vertical_span)
    } else {
        Ok(vertical_span - 1)
    }
}

fn cleanup<W: Write>(w: &mut W, last_height: usize) -> io::Result<()> {
    queue!(w, cursor::MoveToColumn(0))?;
    if last_height > 0 {
        queue!(w, cursor::MoveUp(last_height as u16))?;
    }
    queue!(w, terminal::Clear(ClearType::FromCursorDown))?;
    queue!(w, cursor::Show, EnableLineWrap)?;
    w.flush()?;
    terminal::disable_raw_mode()?;
    Ok(())
}
