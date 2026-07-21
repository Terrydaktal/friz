# friz

`friz` is a fast interactive line selector for shell pipelines.
It reads candidate lines from `stdin`, uses `/dev/tty` for interaction, and prints the selected line to `stdout`.

## Current Behavior
- Case-insensitive exact path matching and ranking through
  `fuzzy_rank::path::bulk`.
- Query terms match literally in path order. Compact terms can reconstruct
  ordered path tokens, so `geminipackages` matches `gemini-cli/packages`.
- Progressive ingestion of large inputs in `20,000`-line chunks.
- Optional `--source` mode that launches a command and reads its stdout.
- Optional `--highlight-match`/`--match-red` rendering for visible query matches.
- Optional `--hyperlink` rendering using terminal OSC-8 `file://` links.
- Visible paths use `LS_COLORS`-compatible directory, symlink, executable, and
  filename-pattern colors; file metadata is checked only for displayed rows.
- Optional live source reloads that replace candidates while the picker is open.
- Optimized `unearth --index "*" -H` sources read Unearth's per-root fast-start
  snapshot. Its count and first 128 matching paths are loaded synchronously for
  the initial frame; remaining records stream in `20,000`-path chunks.
- Friz does not own or create persistent path data. Unearth owns snapshot
  generation, atomic replacement, and purge. Friz falls back to direct SQLite
  loading when a compatible snapshot is unavailable.
- Parallel search and full-result sorting with `rayon`.
- In-place terminal rendering with both default and `--reverse` layouts.
- `jemalloc` as global allocator for high-churn workloads.

## Project Structure

```text
.
├── .gitignore
├── Cargo.lock
├── Cargo.toml
├── README.md
└── src
    └── main.rs
```

- `src/main.rs`: Full application pipeline (arg parsing, stdin ingestion, background search, TUI rendering, key handling, and selection output).

## Installation

```bash
cargo build --release
cp target/release/friz ~/.local/bin/friz
```

## Inputs and Outputs
- Input: newline-delimited candidates from `stdin`.
- Interactive control: keyboard events from `/dev/tty`.
- Output on `Enter`: selected line written to `stdout`.
- Output on `Esc` / `Ctrl+C`: no selection printed.

## Usage

```bash
find . -type f | friz
find . -maxdepth 4 | friz --reverse --height 40% --header="Select path"
unearth --index-refresh /mnt/data
friz --reverse --header="Select path" --source unearth --index "*" -d -H --color=never /mnt/data
friz --reverse --refresh-source-once --header="Select path" --source unearth --index "*" -d -H --color=never /mnt/data
friz --reverse --live-source --header="Select path" --source unearth --index "*" -d -H --color=never /mnt/data
friz --reverse --highlight-match --hyperlink --source unearth --index "*" -d -H --color=never /mnt/data
```

## CLI Options
- `--reverse`: top-down layout (prompt first, results below).
- `--height <N>` or `--height=<N>`: list height as percent of terminal height (`40` and `40%` are both accepted).
- `--header=<text>`: optional header line.
- `--highlight-match` or `--match-red`: color query-matched characters red in visible rows.
- `--hyperlink`: wrap visible absolute paths in terminal OSC-8 `file://` hyperlinks.
- `--live-source`: re-run `--source` every 5 seconds and replace the candidate list.
- `--refresh-source-once`: run one immediate source refresh, replace the candidate list once, then stop refreshing.
- `--source-refresh-ms <N>` or `--source-refresh-ms=<N>`: set live source reload interval.
- `--source <command> [args...]`: launch a command and use its stdout as the candidate stream.

Note: header parsing is currently `--header=<text>` form.

## Keyboard Shortcuts
- `Enter`: accept selection.
- `Esc` or `Ctrl+C`: cancel.
- `Up` or `Ctrl+P`: move selection up.
- `Down` or `Ctrl+N`: move selection down.
- `Backspace`: delete one character.
- `Ctrl+W`, `Ctrl+Backspace`, or `Ctrl+H`: delete previous segment up to `/` or space.

## Pipeline Order
1. Parse CLI flags.
2. Open `/dev/tty` for interactive input/output while preserving piped `stdin` or launching `--source`.
3. For an optimized indexed Unearth source, read the snapshot header and first
   128 selected paths before rendering; otherwise begin with an empty source.
4. Reader thread streams the snapshot, SQLite fallback, or source lines into
   chunk storage.
5. Requested source refreshes begin only after initial indexed ingestion, so a
   filesystem walk does not compete with cold snapshot/database reads.
6. Search thread recomputes matches when query/data versions change.
7. Render loop updates the TUI when state version changes.
8. On `Enter`, print the selected line and clean up terminal state.

## Implementation Notes
- Shared state uses fine-grained `Mutex` + `AtomicUsize` fields to reduce lock contention.
- Optimized Unearth sources use the versioned `<root-hash>.snapshot` beside
  `~/.cache/unearth/index/unearth.db` (or the corresponding `$XDG_CACHE_HOME`
  path). The snapshot header supplies final all/file/directory counts without
  scanning SQLite.
- The UI tracks advertised source count separately from loaded record count.
  Empty-query navigation is bounded by loaded records, while the first frame can
  display the final `total/total` count immediately.
- Snapshots contain hidden paths and are currently selected only for `-H` /
  `--hidden` indexed sources. Other filter combinations use the SQLite fallback.
- Search aborts stale work using atomic query version checks.
- Result ordering uses fuzzy-rank's exact-path pipeline: exact phrase,
  subphrase vector, exact coverage, ordered compound coverage, segment,
  position, caller score, insertions, depth, and path key. Source index resolves
  duplicate-path ties. Trailing path separators do not create empty basename
  components or increase ranked path depth.
- Rendering clears previous frame by tracked height to avoid progressive frame stacking.
