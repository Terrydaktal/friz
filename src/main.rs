use rayon::prelude::*;
use rusqlite::{params, Connection};
use std::collections::hash_map::DefaultHasher;
use std::fs::File;
use std::hash::{Hash, Hasher};
use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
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
use tikv_jemallocator::Jemalloc;

#[global_allocator]
static GLOBAL: Jemalloc = Jemalloc;

const CHUNK_SIZE: usize = 20_000;
const FIRST_LIVE_CHUNK_SIZE: usize = 1_000;

// 1. CLI ARGUMENT PARSER
#[derive(Clone)]
struct AppConfig {
    height_percent: Option<f32>,
    reverse: bool,
    header: Option<String>,
    source_command: Option<Vec<String>>,
    source_refresh: Option<Duration>,
    source_refresh_once: bool,
}

fn parse_args() -> AppConfig {
    let mut config = AppConfig {
        height_percent: None,
        reverse: false,
        header: None,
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

fn publish_source_chunk(state: &State, chunk: Vec<String>) {
    let chunk_len = chunk.len();
    if chunk_len == 0 {
        return;
    }

    {
        let mut chunks = state.chunks.lock().unwrap();
        chunks.push(Arc::new(chunk));
    }
    state.total_len.fetch_add(chunk_len, Ordering::SeqCst);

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
    root: String,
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
    Some(UnearthIndexSource {
        root,
        hidden,
        dirs_only,
        files_only,
        command_key: command.to_vec(),
    })
}

fn cache_base_dir() -> Option<PathBuf> {
    if let Ok(dir) = std::env::var("XDG_CACHE_HOME") {
        return Some(PathBuf::from(dir).join("friz").join("sources"));
    }
    std::env::var("HOME").ok().map(|home| {
        PathBuf::from(home)
            .join(".cache")
            .join("friz")
            .join("sources")
    })
}

fn source_cache_path(source: &UnearthIndexSource) -> Option<PathBuf> {
    let mut hasher = DefaultHasher::new();
    source.command_key.hash(&mut hasher);
    Some(cache_base_dir()?.join(format!("{:016x}.bin", hasher.finish())))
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

fn publish_chunk_and_cache(
    state: &State,
    cache: &mut Option<BufWriter<File>>,
    chunk: Vec<String>,
) -> io::Result<()> {
    if let Some(writer) = cache.as_mut() {
        for line in &chunk {
            write_binary_record(writer, line)?;
        }
    }
    publish_source_chunk(state, chunk);
    Ok(())
}

fn write_binary_record<W: Write>(writer: &mut W, line: &str) -> io::Result<()> {
    let len = u32::try_from(line.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "line too long"))?;
    writer.write_all(&len.to_le_bytes())?;
    writer.write_all(line.as_bytes())
}

fn read_binary_cached_chunks(path: &Path) -> io::Result<Vec<Arc<Vec<String>>>> {
    let file = File::open(path)?;
    let mut reader = BufReader::with_capacity(1024 * 1024, file);
    let mut chunks = Vec::new();
    let mut batch = Vec::with_capacity(CHUNK_SIZE);
    loop {
        let mut len_buf = [0u8; 4];
        match reader.read_exact(&mut len_buf) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => break,
            Err(err) => return Err(err),
        }
        let len = u32::from_le_bytes(len_buf) as usize;
        let mut bytes = vec![0u8; len];
        reader.read_exact(&mut bytes)?;
        batch.push(String::from_utf8_lossy(&bytes).into_owned());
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

fn load_cached_source_into_state(source: &UnearthIndexSource, state: &State) -> io::Result<bool> {
    let Some(path) = source_cache_path(source) else {
        return Ok(false);
    };
    if !path.is_file() {
        return Ok(false);
    }
    let chunks = read_binary_cached_chunks(&path)?;
    let total_len: usize = chunks.iter().map(|chunk| chunk.len()).sum();
    {
        let mut state_chunks = state.chunks.lock().unwrap();
        *state_chunks = chunks;
    }
    state.total_len.store(total_len, Ordering::SeqCst);
    state.selection_index.store(0, Ordering::SeqCst);
    state.ui_version.fetch_add(1, Ordering::SeqCst);
    Ok(true)
}

fn write_batch_to_cache(cache: &mut Option<BufWriter<File>>, batch: &[String]) -> io::Result<()> {
    if let Some(writer) = cache.as_mut() {
        for line in batch {
            write_binary_record(writer, line)?;
        }
    }
    Ok(())
}

fn read_unearth_index_direct(
    source: &UnearthIndexSource,
    state: &State,
    publish: bool,
) -> io::Result<()> {
    let root = normalize_index_root(&source.root)?;
    let root_prefix = index_path_prefix(&root);
    let conn = Connection::open(unearth_index_db_path()?).map_err(io::Error::other)?;
    let mut stmt = conn
        .prepare(
            "SELECT d.path, s.value, e.kind
             FROM entries e
             JOIN dirs d ON e.dir_id = d.id
             JOIN strings s ON e.name_id = s.id
             WHERE d.path = ?1 OR d.path LIKE ?2",
        )
        .map_err(io::Error::other)?;
    let mut rows = stmt
        .query(params![root, format!("{}%", root_prefix)])
        .map_err(io::Error::other)?;

    let cache_path = source_cache_path(source);
    let tmp_path = cache_path
        .as_ref()
        .map(|path| path.with_extension("bin.tmp"));
    let mut cache_writer = if let Some(path) = tmp_path.as_ref() {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        Some(BufWriter::with_capacity(1024 * 1024, File::create(path)?))
    } else {
        None
    };

    let mut batch = Vec::with_capacity(FIRST_LIVE_CHUNK_SIZE);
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
        if batch.len() >= FIRST_LIVE_CHUNK_SIZE {
            if publish {
                publish_chunk_and_cache(state, &mut cache_writer, batch)?;
            } else {
                write_batch_to_cache(&mut cache_writer, &batch)?;
            }
            batch = Vec::with_capacity(FIRST_LIVE_CHUNK_SIZE);
        }
    }
    if publish {
        publish_chunk_and_cache(state, &mut cache_writer, batch)?;
    } else {
        write_batch_to_cache(&mut cache_writer, &batch)?;
    }
    if let Some(mut writer) = cache_writer {
        writer.flush()?;
        if let (Some(tmp), Some(final_path)) = (tmp_path.as_ref(), cache_path.as_ref()) {
            std::fs::rename(tmp, final_path)?;
        }
    }
    Ok(())
}

fn plain_unearth_command(source: &UnearthIndexSource) -> Vec<String> {
    source
        .command_key
        .iter()
        .filter(|arg| arg.as_str() != "--index")
        .cloned()
        .collect()
}

fn write_chunks_to_source_cache(
    source: &UnearthIndexSource,
    chunks: &[Arc<Vec<String>>],
) -> io::Result<()> {
    let Some(cache_path) = source_cache_path(source) else {
        return Ok(());
    };
    let tmp_path = cache_path.with_extension("bin.tmp");
    if let Some(parent) = tmp_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut writer = BufWriter::with_capacity(1024 * 1024, File::create(&tmp_path)?);
    for chunk in chunks {
        for line in chunk.iter() {
            write_binary_record(&mut writer, line)?;
        }
    }
    writer.flush()?;
    std::fs::rename(tmp_path, cache_path)?;
    Ok(())
}

fn refresh_source_with_plain_unearth(
    source: &UnearthIndexSource,
) -> io::Result<Vec<Arc<Vec<String>>>> {
    let command = plain_unearth_command(source);
    let chunks = read_source_command(&command)?;
    write_chunks_to_source_cache(source, &chunks)?;
    Ok(chunks)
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
        chunks: Mutex::new(Vec::new()),
        total_len: AtomicUsize::new(0),
        query: Mutex::new(String::new()),
        matches: Mutex::new(Arc::new(Vec::new())),
        selection_index: AtomicUsize::new(0),
        ui_version: AtomicUsize::new(0),
        query_version: AtomicUsize::new(0),
    });

    // 2. BACKGROUND READER (Hyper-Optimized Allocations)
    let state_reader = Arc::clone(&state);
    if let Some(source) = optimized_unearth_source {
        let refresh_interval = app_config.source_refresh;
        let refresh_once = app_config.source_refresh_once;
        thread::spawn(move || {
            let had_cache = load_cached_source_into_state(&source, &state_reader).unwrap_or(false);
            if !had_cache {
                {
                    let mut chunks = state_reader.chunks.lock().unwrap();
                    chunks.clear();
                }
                state_reader.total_len.store(0, Ordering::SeqCst);
                state_reader.selection_index.store(0, Ordering::SeqCst);
                state_reader.ui_version.fetch_add(1, Ordering::SeqCst);
            }
            if !had_cache {
                let _ = read_unearth_index_direct(&source, &state_reader, true);
            }

            if refresh_once || refresh_interval.is_some() {
                if let Ok(new_chunks) = source_cache_path(&source)
                    .ok_or_else(|| io::Error::other("missing source cache path"))
                    .and_then(|_| refresh_source_with_plain_unearth(&source))
                {
                    let total_len: usize = new_chunks.iter().map(|chunk| chunk.len()).sum();
                    {
                        let mut chunks = state_reader.chunks.lock().unwrap();
                        *chunks = new_chunks;
                    }
                    state_reader.total_len.store(total_len, Ordering::SeqCst);
                    state_reader.selection_index.store(0, Ordering::SeqCst);
                    if !state_reader.query.lock().unwrap().is_empty() {
                        state_reader.query_version.fetch_add(1, Ordering::SeqCst);
                    }
                    state_reader.ui_version.fetch_add(1, Ordering::SeqCst);
                }
            }

            if let Some(interval) = refresh_interval {
                loop {
                    thread::sleep(interval);
                    if let Ok(new_chunks) = source_cache_path(&source)
                        .ok_or_else(|| io::Error::other("missing source cache path"))
                        .and_then(|_| refresh_source_with_plain_unearth(&source))
                    {
                        let total_len: usize = new_chunks.iter().map(|chunk| chunk.len()).sum();
                        {
                            let mut chunks = state_reader.chunks.lock().unwrap();
                            *chunks = new_chunks;
                        }
                        state_reader.total_len.store(total_len, Ordering::SeqCst);
                        state_reader.selection_index.store(0, Ordering::SeqCst);
                        if !state_reader.query.lock().unwrap().is_empty() {
                            state_reader.query_version.fetch_add(1, Ordering::SeqCst);
                        }
                        state_reader.ui_version.fetch_add(1, Ordering::SeqCst);
                    }
                }
            }
        });
    } else if let Some((command, refresh_interval)) = live_source {
        let command = command.clone();
        thread::spawn(move || {
            let _ = stream_first_source_command(&command, &state_reader);

            loop {
                thread::sleep(refresh_interval);
                if let Ok(new_chunks) = read_source_command(&command) {
                    let total_len: usize = new_chunks.iter().map(|chunk| chunk.len()).sum();
                    {
                        let mut chunks = state_reader.chunks.lock().unwrap();
                        *chunks = new_chunks;
                    }
                    state_reader.total_len.store(total_len, Ordering::SeqCst);
                    state_reader.selection_index.store(0, Ordering::SeqCst);
                    if !state_reader.query.lock().unwrap().is_empty() {
                        state_reader.query_version.fetch_add(1, Ordering::SeqCst);
                    }
                    state_reader.ui_version.fetch_add(1, Ordering::SeqCst);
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
                    let chunk = Arc::new(local_batch);
                    local_batch = Vec::with_capacity(CHUNK_SIZE);

                    {
                        let mut chunks = state_reader.chunks.lock().unwrap();
                        chunks.push(chunk);
                    }
                    state_reader
                        .total_len
                        .fetch_add(CHUNK_SIZE, Ordering::SeqCst);

                    let q = state_reader.query.lock().unwrap();
                    if !q.is_empty() {
                        state_reader.query_version.fetch_add(1, Ordering::SeqCst);
                    }
                    state_reader.ui_version.fetch_add(1, Ordering::SeqCst);
                }
            }

            if !local_batch.is_empty() {
                let chunk_len = local_batch.len();
                let chunk = Arc::new(local_batch);
                {
                    let mut chunks = state_reader.chunks.lock().unwrap();
                    chunks.push(chunk);
                }
                state_reader
                    .total_len
                    .fetch_add(chunk_len, Ordering::SeqCst);
                let q = state_reader.query.lock().unwrap();
                if !q.is_empty() {
                    state_reader.query_version.fetch_add(1, Ordering::SeqCst);
                }
                state_reader.ui_version.fetch_add(1, Ordering::SeqCst);
            }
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
            let current_total_len = state_search.total_len.load(Ordering::SeqCst);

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

                let mut new_matches: Vec<MatchIndices> = chunks
                    .par_iter()
                    .enumerate()
                    .filter_map(|(chunk_idx, chunk)| {
                        // ATOMIC ABORT: No more Mutex locking for every chunk!
                        if state_search_par.query_version.load(Ordering::Relaxed) != current_q_ver {
                            return None;
                        }

                        let mut processed = Vec::new();

                        for (item_idx, line) in chunk.iter().enumerate() {
                            let line_lower = line.to_lowercase();
                            let mut all_found = true;
                            let mut indices = Vec::new();

                            for part in &terms {
                                let mut search_start = 0;
                                let mut found_part = false;

                                while let Some(pos) = line_lower[search_start..].find(part) {
                                    let actual_pos = search_start + pos;
                                    if line_lower.len() == line.len() {
                                        for i in 0..part.len() {
                                            indices.push(actual_pos + i);
                                        }
                                    } else {
                                        indices.push(actual_pos);
                                    }
                                    found_part = true;
                                    search_start = actual_pos + part.len();
                                    if part.is_empty() {
                                        break;
                                    }
                                }

                                if !found_part {
                                    all_found = false;
                                    break;
                                }
                            }

                            if all_found {
                                indices.sort_unstable();
                                indices.dedup();

                                // Prioritize paths whose final segment (file/final dir name)
                                // contains one or more query terms.
                                let trimmed = line_lower.trim_end_matches('/');
                                let tail = if trimmed.is_empty() {
                                    line_lower.as_str()
                                } else {
                                    trimmed.rsplit('/').next().unwrap_or(trimmed)
                                };
                                let tail_term_hits = terms
                                    .iter()
                                    .filter(|part| !part.is_empty() && tail.contains(part.as_str()))
                                    .count()
                                    as i32;
                                let tail_bonus = if tail_term_hits > 0 {
                                    4000 + (tail_term_hits - 1) * 1500
                                } else {
                                    0
                                };
                                let base_score = 20000i32.saturating_sub(line.len() as i32);
                                let final_score =
                                    (base_score + tail_bonus).clamp(0, u16::MAX as i32) as u16;

                                processed.push(MatchIndices {
                                    index: offsets[chunk_idx].saturating_add(item_idx) as u32,
                                    score: final_score,
                                    indices,
                                    exact: true,
                                });
                            }
                        }
                        Some(processed)
                    })
                    .flatten()
                    .collect();

                if state_search.query_version.load(Ordering::SeqCst) == current_q_ver {
                    new_matches.sort_unstable_by(|a, b| {
                        b.score.cmp(&a.score).then_with(|| a.index.cmp(&b.index))
                    });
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
                    state.total_len.load(Ordering::SeqCst)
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
            let (q, sel, matches, chunks, total_len) = {
                let q_val = state.query.lock().unwrap().clone();
                let matches_val = Arc::clone(&*state.matches.lock().unwrap());
                let chunks_val = state.chunks.lock().unwrap().clone();
                (
                    q_val,
                    state.selection_index.load(Ordering::SeqCst),
                    matches_val,
                    chunks_val,
                    state.total_len.load(Ordering::SeqCst),
                )
            };
            last_rendered_height = render(
                &mut tty_out,
                &q,
                sel,
                &matches,
                &chunks,
                total_len,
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
                                state.total_len.load(Ordering::SeqCst)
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
                                    state.total_len.load(Ordering::SeqCst)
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
                                    state.total_len.load(Ordering::SeqCst)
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

// 6. BI-DIRECTIONAL LAYOUT RENDERER
fn render<W: Write>(
    w: &mut W,
    query: &str,
    selection_index: usize,
    matches: &[MatchIndices],
    chunks: &[Arc<Vec<String>>],
    total_len: usize,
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
        total_len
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

        queue!(w, style::SetForegroundColor(base_color))?;
        if is_selected {
            queue!(w, style::SetAttribute(style::Attribute::Bold))?;
            write!(w, "> ")?;
        } else {
            write!(w, "  ")?;
        }

        for (char_idx, c) in line.char_indices() {
            if char_indices.contains(&char_idx) {
                queue!(w, style::SetForegroundColor(Color::Red))?;
                write!(w, "{}", c)?;
                queue!(w, style::SetForegroundColor(base_color))?;
            } else {
                write!(w, "{}", c)?;
            }
        }
        write!(w, "\r\n")?;
        queue!(w, style::SetAttribute(style::Attribute::Reset))?;
        queue!(w, style::ResetColor)?;
        Ok(())
    };

    let count_info = format!("{}/{}", total_results, total_len);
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
