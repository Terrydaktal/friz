use std::fs::File;
use std::io::{self, BufRead, BufReader, Read};
use std::os::unix::io::{AsRawFd, FromRawFd};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use crate::config::AppConfig;
use crate::state::State;
const CHUNK_SIZE: usize = 20_000;
const FIRST_LIVE_CHUNK_SIZE: usize = 1_000;
const UNEARTH_INDEX_SNAPSHOT_MAGIC: &[u8; 8] = b"UNRTHS01";
const MAX_SNAPSHOT_PATH_BYTES: usize = 1024 * 1024;

pub(crate) fn open_input_source(
    config: &AppConfig,
) -> io::Result<(Box<dyn Read + Send>, Option<Child>)> {
    if let Some(command) = &config.source_command {
        let mut child = Command::new(source_program(command)?)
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
    let mut child = Command::new(source_program(command)?)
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
        trim_line_ending(&mut line);
        local_batch.push(line.clone());
        if local_batch.len() >= CHUNK_SIZE {
            chunks.push(Arc::new(local_batch));
            local_batch = Vec::with_capacity(CHUNK_SIZE);
        }
    }
    if !local_batch.is_empty() {
        chunks.push(Arc::new(local_batch));
    }
    ensure_child_success(child.wait()?, command)?;
    Ok(chunks)
}

pub(crate) fn publish_source_chunk(state: &State, chunk: Vec<String>) {
    state.append_chunk(chunk, true);
}

pub(crate) fn replace_source_chunks(state: &State, chunks: Vec<Arc<Vec<String>>>) {
    state.replace_chunks(chunks);
}

pub(crate) fn stream_input(
    input_source: Box<dyn Read + Send>,
    source_child: Option<Child>,
    state: &State,
) -> io::Result<()> {
    let mut reader = BufReader::with_capacity(1024 * 1024, input_source);
    let mut source_child = source_child;
    let mut local_batch = Vec::with_capacity(CHUNK_SIZE);
    let mut line = String::new();

    loop {
        let bytes_read = reader.read_line(&mut line)?;
        if bytes_read == 0 {
            break;
        }

        trim_line_ending(&mut line);
        local_batch.push(line.clone());
        line.clear();

        if local_batch.len() >= CHUNK_SIZE {
            publish_source_chunk(state, local_batch);
            local_batch = Vec::with_capacity(CHUNK_SIZE);
        }
    }

    publish_source_chunk(state, local_batch);
    if let Some(mut child) = source_child.take() {
        let status = child.wait()?;
        if !status.success() {
            return Err(io::Error::other(format!(
                "source command exited with {status}"
            )));
        }
    }
    Ok(())
}

pub(crate) fn stream_first_source_command(command: &[String], state: &State) -> io::Result<()> {
    let mut child = Command::new(source_program(command)?)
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

    state.reset_chunks();

    loop {
        line.clear();
        let bytes_read = reader.read_line(&mut line)?;
        if bytes_read == 0 {
            break;
        }
        trim_line_ending(&mut line);
        local_batch.push(line.clone());
        if local_batch.len() >= FIRST_LIVE_CHUNK_SIZE {
            publish_source_chunk(state, local_batch);
            local_batch = Vec::with_capacity(FIRST_LIVE_CHUNK_SIZE);
        }
    }
    publish_source_chunk(state, local_batch);
    ensure_child_success(child.wait()?, command)?;
    Ok(())
}

fn ensure_child_success(status: std::process::ExitStatus, command: &[String]) -> io::Result<()> {
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "source command {:?} exited with {status}",
            command.first().map(String::as_str).unwrap_or("<empty>")
        )))
    }
}

fn source_program(command: &[String]) -> io::Result<&str> {
    command
        .first()
        .map(String::as_str)
        .filter(|program| !program.is_empty())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "source command is empty"))
}

fn trim_line_ending(line: &mut String) {
    if line.ends_with('\n') {
        line.pop();
    }
    if line.ends_with('\r') {
        line.pop();
    }
}

#[derive(Clone)]
pub(crate) struct UnearthIndexSource {
    pub(crate) command_key: Vec<String>,
    pub(crate) root: String,
    pub(crate) dirs_only: bool,
    pub(crate) files_only: bool,
    pub(crate) include_hidden: bool,
}

pub(crate) struct UnearthSnapshot {
    pub(crate) total_len: usize,
    pub(crate) chunks: Vec<Arc<Vec<String>>>,
}

fn option_value_count(arg: &str) -> usize {
    if arg.starts_with("--sort=") {
        return 1;
    }
    if arg.contains('=') {
        return 0;
    }
    match arg {
        "--color" | "--path" | "--timeout" | "--limit" | "--threads" | "--recent"
        | "--watch-metrics" => 1,
        "--sort" => 2,
        _ => 0,
    }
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
    let mut explicit_path = None;
    let mut skip_values = 0;
    let mut capture_path = false;
    let mut dirs_only = false;
    let mut files_only = false;
    let mut include_hidden = false;

    for arg in command.iter().skip(1) {
        if skip_values > 0 {
            skip_values -= 1;
            if capture_path {
                explicit_path = Some(arg.clone());
                capture_path = false;
            }
            continue;
        }
        if let Some(path) = arg.strip_prefix("--path=") {
            explicit_path = Some(path.to_string());
            continue;
        }
        if arg == "--path" {
            skip_values = 1;
            capture_path = true;
            continue;
        }
        let value_count = option_value_count(arg);
        if value_count > 0 {
            skip_values = value_count;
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
    let root_arg = explicit_path
        .as_deref()
        .or_else(|| positionals.get(1).map(String::as_str))
        .unwrap_or(".");
    let root = normalize_unearth_root(root_arg);
    Some(UnearthIndexSource {
        command_key: command.to_vec(),
        root,
        dirs_only,
        files_only,
        include_hidden,
    })
}

/// Rewrite an Unearth source for a database-free invocation. This is used by
/// the phone/Termux mode; desktop Friz keeps its existing indexed-source path.
pub(crate) fn force_unearth_live_command(command: &mut Option<Vec<String>>) {
    let Some(command) = command else {
        return;
    };
    let Some(executable) = command.first() else {
        return;
    };
    if Path::new(executable)
        .file_name()
        .is_none_or(|name| name != "unearth")
    {
        return;
    }
    let mut rewritten = Vec::with_capacity(command.len() + 1);
    rewritten.push(command[0].clone());
    let mut has_live = false;
    for argument in command.iter().skip(1) {
        match argument.as_str() {
            "--index" | "--index-if-watched" | "--index-binary" => {}
            "--live" | "--no-index" => has_live = true,
            _ => rewritten.push(argument.clone()),
        }
    }
    if !has_live {
        rewritten.insert(1, "--live".to_string());
    }
    *command = rewritten;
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

pub(crate) fn read_unearth_snapshot(
    mut reader: impl BufRead,
    source: &UnearthIndexSource,
) -> Option<UnearthSnapshot> {
    if !source.include_hidden {
        return None;
    }

    let mut magic = [0u8; 8];
    reader.read_exact(&mut magic).ok()?;
    if &magic != UNEARTH_INDEX_SNAPSHOT_MAGIC {
        return None;
    }

    let stored_root_len = read_u32(&mut reader).ok()? as usize;
    if stored_root_len != source.root.len() {
        return None;
    }
    let mut stored_root = vec![0u8; stored_root_len];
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
    let all_len = usize::try_from(all).ok()?;
    let mut chunks = Vec::new();
    let mut local_batch = Vec::with_capacity(CHUNK_SIZE.min(total_len));
    let mut loaded_len = 0usize;

    for _ in 0..all_len {
        let mut kind = [0u8; 1];
        reader.read_exact(&mut kind).ok()?;
        let path_len = read_u32(&mut reader).ok()? as usize;
        if path_len > MAX_SNAPSHOT_PATH_BYTES {
            return None;
        }
        if !snapshot_kind_matches(source, kind[0]) {
            let mut left = path_len;
            while left > 0 {
                let available = reader.fill_buf().ok()?.len().min(left);
                if available == 0 {
                    return None;
                }
                reader.consume(available);
                left -= available;
            }
            continue;
        }
        let mut path = vec![0u8; path_len];
        reader.read_exact(&mut path).ok()?;
        local_batch.push(String::from_utf8(path).ok()?);
        loaded_len = loaded_len.checked_add(1)?;
        if local_batch.len() >= CHUNK_SIZE {
            chunks.push(Arc::new(local_batch));
            local_batch = Vec::with_capacity(CHUNK_SIZE.min(total_len.saturating_sub(loaded_len)));
        }
    }
    if !local_batch.is_empty() {
        chunks.push(Arc::new(local_batch));
    }
    if loaded_len != total_len {
        return None;
    }

    let mut trailing = [0u8; 1];
    if reader.read(&mut trailing).ok()? != 0 {
        return None;
    }

    Some(UnearthSnapshot { total_len, chunks })
}

pub(crate) fn unearth_snapshot(source: &UnearthIndexSource) -> Option<UnearthSnapshot> {
    let reader = BufReader::with_capacity(
        8 * 1024 * 1024,
        File::open(unearth_snapshot_path(&source.root)?).ok()?,
    );
    read_unearth_snapshot(reader, source)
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
    refresh_once: bool,
    refresh_interval: Option<Duration>,
) {
    let command = watched_unearth_command(source);
    if let Ok(chunks) = read_source_command(&command) {
        replace_source_chunks(state, chunks);
    }
    if refresh_once {
        return;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unearth_index_sources_use_watched_index_with_scan_fallback() {
        let command = vec![
            "unearth".to_string(),
            "--index".to_string(),
            "*".to_string(),
            "-d".to_string(),
            "-H".to_string(),
            "/home/lewis".to_string(),
        ];
        let source = detect_unearth_index_source(&command).expect("indexed Unearth source");

        assert_eq!(
            watched_unearth_command(&source),
            vec![
                "unearth",
                "--index-if-watched",
                "*",
                "-d",
                "-H",
                "/home/lewis"
            ]
        );
    }

    #[test]
    fn explicit_index_if_watched_is_preserved() {
        let command = vec![
            "unearth".to_string(),
            "--index-if-watched".to_string(),
            "*".to_string(),
            "/tmp".to_string(),
        ];
        let source = detect_unearth_index_source(&command).expect("watched Unearth source");

        assert_eq!(watched_unearth_command(&source), command);
    }

    #[test]
    fn force_live_rewrites_indexed_unearth_command() {
        let mut command = Some(vec![
            "unearth".to_string(),
            "--index".to_string(),
            "*".to_string(),
            "-F".to_string(),
            "/sdcard".to_string(),
        ]);

        force_unearth_live_command(&mut command);

        assert_eq!(
            command.unwrap(),
            vec!["unearth", "--live", "*", "-F", "/sdcard"]
        );
    }

    #[test]
    fn unearth_option_values_are_not_mistaken_for_the_search_root() {
        let command = vec![
            "unearth".to_string(),
            "--index".to_string(),
            "*".to_string(),
            "--limit".to_string(),
            "100".to_string(),
            "--sort".to_string(),
            "name".to_string(),
            "asc".to_string(),
            "--path".to_string(),
            "/tmp".to_string(),
            "-H".to_string(),
        ];
        let source = detect_unearth_index_source(&command).expect("indexed Unearth source");

        assert_eq!(source.root, "/tmp");
    }

    #[test]
    fn complete_snapshot_provides_only_the_requested_type() {
        let source = UnearthIndexSource {
            command_key: Vec::new(),
            root: "/example".to_string(),
            dirs_only: true,
            files_only: false,
            include_hidden: true,
        };
        let mut snapshot = Vec::new();
        snapshot.extend_from_slice(UNEARTH_INDEX_SNAPSHOT_MAGIC);
        snapshot.extend_from_slice(&(source.root.len() as u32).to_le_bytes());
        snapshot.extend_from_slice(source.root.as_bytes());
        snapshot.extend_from_slice(&2u64.to_le_bytes());
        snapshot.extend_from_slice(&1u64.to_le_bytes());
        snapshot.extend_from_slice(&1u64.to_le_bytes());
        snapshot.push(0);
        snapshot.extend_from_slice(&17u32.to_le_bytes());
        snapshot.extend_from_slice(b"/example/file.txt");
        snapshot.push(1);
        snapshot.extend_from_slice(&13u32.to_le_bytes());
        snapshot.extend_from_slice(b"/example/dir/");

        let reader = BufReader::with_capacity(3, &snapshot[..]);
        let snapshot = read_unearth_snapshot(reader, &source).expect("complete snapshot");
        assert_eq!(snapshot.total_len, 1);
        assert_eq!(snapshot.chunks.len(), 1);
        assert_eq!(snapshot.chunks[0].as_slice(), ["/example/dir/"]);
    }

    #[test]
    fn corrupt_snapshot_lengths_are_rejected_before_allocation() {
        let source = UnearthIndexSource {
            command_key: Vec::new(),
            root: "/example".to_string(),
            dirs_only: false,
            files_only: false,
            include_hidden: true,
        };
        let mut snapshot = Vec::new();
        snapshot.extend_from_slice(UNEARTH_INDEX_SNAPSHOT_MAGIC);
        snapshot.extend_from_slice(&u32::MAX.to_le_bytes());

        assert!(read_unearth_snapshot(&snapshot[..], &source).is_none());
    }

    #[test]
    fn truncated_or_count_mismatched_snapshots_are_rejected() {
        let source = UnearthIndexSource {
            command_key: Vec::new(),
            root: "/example".to_string(),
            dirs_only: false,
            files_only: false,
            include_hidden: true,
        };
        let mut snapshot = Vec::new();
        snapshot.extend_from_slice(UNEARTH_INDEX_SNAPSHOT_MAGIC);
        snapshot.extend_from_slice(&(source.root.len() as u32).to_le_bytes());
        snapshot.extend_from_slice(source.root.as_bytes());
        snapshot.extend_from_slice(&2u64.to_le_bytes());
        snapshot.extend_from_slice(&1u64.to_le_bytes());
        snapshot.extend_from_slice(&0u64.to_le_bytes());
        snapshot.push(0);
        snapshot.extend_from_slice(&17u32.to_le_bytes());
        snapshot.extend_from_slice(b"/example/file.txt");

        assert!(read_unearth_snapshot(&snapshot[..], &source).is_none());
        let dirs_only = UnearthIndexSource {
            dirs_only: true,
            ..source
        };
        let truncated = &snapshot[..snapshot.len() - 1];
        assert!(read_unearth_snapshot(truncated, &dirs_only).is_none());
    }

    #[test]
    fn failed_source_commands_do_not_publish_partial_output() {
        let command = vec![
            "sh".to_string(),
            "-c".to_string(),
            "printf 'partial\\n'; exit 3".to_string(),
        ];
        assert!(read_source_command(&command).is_err());
        assert!(read_source_command(&[]).is_err());
    }
}
