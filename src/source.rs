use std::fs::File;
use std::io::{self, BufRead, BufReader, Read};
use std::os::unix::io::{AsRawFd, FromRawFd};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use crate::config::AppConfig;
use crate::state::State;
use crate::{
    CHUNK_SIZE, FIRST_LIVE_CHUNK_SIZE, UNEARTH_INDEX_SNAPSHOT_MAGIC, UNEARTH_SNAPSHOT_PREVIEW_SIZE,
};

pub(crate) fn open_input_source(
    config: &AppConfig,
) -> io::Result<(Box<dyn Read + Send>, Option<Child>)> {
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

pub(crate) fn read_source_command(command: &[String]) -> io::Result<Vec<Arc<Vec<String>>>> {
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

pub(crate) fn publish_source_chunk(state: &State, chunk: Vec<String>) {
    publish_source_chunk_with_repaint(state, chunk, true);
}

pub(crate) fn replace_source_chunks(state: &State, chunks: Vec<Arc<Vec<String>>>) {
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

pub(crate) fn stream_first_source_command(command: &[String], state: &State) -> io::Result<()> {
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
pub(crate) struct UnearthIndexSource {
    pub(crate) command_key: Vec<String>,
    pub(crate) root: String,
    pub(crate) dirs_only: bool,
    pub(crate) files_only: bool,
    pub(crate) include_hidden: bool,
}

pub(crate) struct UnearthSnapshotPreview {
    pub(crate) total_len: usize,
    pub(crate) paths: Vec<String>,
}

fn is_flag_with_value(arg: &str) -> bool {
    matches!(
        arg,
        "--color" | "--source-refresh-ms" | "--height" | "--header"
    )
}

pub(crate) fn detect_unearth_index_source(command: &[String]) -> Option<UnearthIndexSource> {
    let exe = Path::new(command.first()?);
    let exe_name = exe.file_name()?.to_string_lossy();
    if exe_name != "unearth" {
        return None;
    }
    if !command
        .iter()
        .any(|arg| arg == "--index" || arg == "--index-if-watched")
    {
        return None;
    }

    let mut positionals = Vec::new();
    let mut skip_next = false;
    let mut dirs_only = false;
    let mut files_only = false;
    let mut include_hidden = false;

    for arg in command.iter().skip(1) {
        if skip_next {
            skip_next = false;
            continue;
        }
        if is_flag_with_value(arg) {
            skip_next = true;
            continue;
        }
        if arg == "--dir" || arg == "-d" {
            dirs_only = true;
            continue;
        }
        if arg == "--file" || arg == "-f" {
            files_only = true;
            continue;
        }
        if arg == "--hidden" || arg == "-H" {
            include_hidden = true;
            continue;
        }
        if arg.starts_with('-') {
            continue;
        } else {
            positionals.push(arg.clone());
        }
    }

    if positionals.first().map(String::as_str) != Some("*") {
        return None;
    }
    let root = normalize_unearth_root(positionals.get(1).map(String::as_str).unwrap_or("."));
    Some(UnearthIndexSource {
        command_key: command.to_vec(),
        root,
        dirs_only,
        files_only,
        include_hidden,
    })
}

fn normalize_unearth_root(root: &str) -> String {
    let expanded = if root == "~" {
        std::env::var_os("HOME").map(PathBuf::from)
    } else if let Some(suffix) = root.strip_prefix("~/") {
        std::env::var_os("HOME").map(|home| PathBuf::from(home).join(suffix))
    } else {
        Some(PathBuf::from(root))
    }
    .unwrap_or_else(|| PathBuf::from(root));

    let normalized = expanded
        .canonicalize()
        .unwrap_or_else(|_| {
            if expanded.is_absolute() {
                expanded
            } else {
                std::env::current_dir()
                    .unwrap_or_else(|_| PathBuf::from("."))
                    .join(expanded)
            }
        })
        .to_string_lossy()
        .trim_end_matches('/')
        .to_string();
    if normalized.is_empty() {
        "/".to_string()
    } else {
        normalized
    }
}

fn stable_root_hash(root: &str) -> u64 {
    root.bytes().fold(0xcbf29ce484222325, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3)
    })
}

fn unearth_snapshot_path(root: &str) -> Option<PathBuf> {
    let cache_home = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".cache")))?;
    Some(
        cache_home
            .join("unearth/index")
            .join(format!("{:016x}.snapshot", stable_root_hash(root))),
    )
}

fn read_u64(reader: &mut impl Read) -> io::Result<u64> {
    let mut bytes = [0u8; 8];
    reader.read_exact(&mut bytes)?;
    Ok(u64::from_le_bytes(bytes))
}

fn read_u32(reader: &mut impl Read) -> io::Result<u32> {
    let mut bytes = [0u8; 4];
    reader.read_exact(&mut bytes)?;
    Ok(u32::from_le_bytes(bytes))
}

fn snapshot_kind_matches(source: &UnearthIndexSource, kind: u8) -> bool {
    match (source.dirs_only, source.files_only) {
        (true, false) => kind == 1,
        (false, true) => kind == 0,
        _ => true,
    }
}

pub(crate) fn read_unearth_snapshot_preview(
    mut reader: impl Read,
    source: &UnearthIndexSource,
) -> Option<UnearthSnapshotPreview> {
    if !source.include_hidden {
        return None;
    }

    let mut magic = [0u8; 8];
    reader.read_exact(&mut magic).ok()?;
    if &magic != UNEARTH_INDEX_SNAPSHOT_MAGIC {
        return None;
    }

    let mut stored_root = vec![0u8; read_u32(&mut reader).ok()? as usize];
    reader.read_exact(&mut stored_root).ok()?;
    if stored_root != source.root.as_bytes() {
        return None;
    }

    let all = read_u64(&mut reader).ok()?;
    let files = read_u64(&mut reader).ok()?;
    let dirs = read_u64(&mut reader).ok()?;
    let count = match (source.dirs_only, source.files_only) {
        (true, false) => dirs,
        (false, true) => files,
        _ => all,
    };
    let total_len = usize::try_from(count).ok()?;
    let mut paths = Vec::with_capacity(UNEARTH_SNAPSHOT_PREVIEW_SIZE);
    while paths.len() < UNEARTH_SNAPSHOT_PREVIEW_SIZE {
        let mut kind = [0u8; 1];
        match reader.read_exact(&mut kind) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => break,
            Err(_) => return None,
        }
        let path_len = read_u32(&mut reader).ok()? as usize;
        let mut path = vec![0u8; path_len];
        reader.read_exact(&mut path).ok()?;
        if snapshot_kind_matches(source, kind[0]) {
            paths.push(String::from_utf8(path).ok()?);
        }
    }

    Some(UnearthSnapshotPreview { total_len, paths })
}

pub(crate) fn unearth_snapshot_preview(
    source: &UnearthIndexSource,
) -> Option<UnearthSnapshotPreview> {
    let reader = BufReader::new(File::open(unearth_snapshot_path(&source.root)?).ok()?);
    read_unearth_snapshot_preview(reader, source)
}

pub(crate) fn watched_unearth_command(source: &UnearthIndexSource) -> Vec<String> {
    source
        .command_key
        .iter()
        .map(|arg| {
            if arg == "--index" {
                "--index-if-watched".to_string()
            } else {
                arg.clone()
            }
        })
        .collect()
}

pub(crate) fn run_optimized_source_refreshes(
    source: &UnearthIndexSource,
    state: &State,
    _refresh_once: bool,
    refresh_interval: Option<Duration>,
) {
    let command = watched_unearth_command(source);
    if let Ok(chunks) = read_source_command(&command) {
        replace_source_chunks(state, chunks);
    }
    // The initial authoritative read satisfies --refresh-source-once. A periodic
    // source repeats Unearth's watched-index-or-scan decision each interval.
    while let Some(interval) = refresh_interval {
        thread::sleep(interval);
        if let Ok(new_chunks) = read_source_command(&command) {
            replace_source_chunks(state, new_chunks);
        }
    }
}

pub(crate) fn chunk_offsets(chunks: &[Arc<Vec<String>>]) -> Vec<usize> {
    let mut offsets = Vec::with_capacity(chunks.len());
    let mut next = 0usize;
    for chunk in chunks {
        offsets.push(next);
        next = next.saturating_add(chunk.len());
    }
    offsets
}

pub(crate) fn line_at_global_index(chunks: &[Arc<Vec<String>>], global_idx: usize) -> Option<&str> {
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
