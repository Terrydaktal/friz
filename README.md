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
  Friz also appends `*` for executables, `@` for symlinks, `/` for directories,
  `|` for FIFOs, `=` for sockets, `#` for block devices, and `%` for character
  devices. Existing trailing directory separators are not duplicated.
- Optional live source reloads that replace candidates while the picker is open.
  Unearth indexed sources are transparently invoked with `--index-if-watched`:
  a clean watcher covering the requested root serves current SQLite rows, while
  an absent, stopped, dirty, or non-covering watcher causes a filesystem scan.
- Friz does not inspect watcher tables, SQLite, manifests, or deltas. For `-H`
  sources it reads the versioned Unearth snapshot header and first 128 matching
  path records for an immediate count and visible preview. Unearth exclusively
  owns watcher coverage and persistence policy; its watched-index query or
  fallback scan remains the authoritative candidate source.
- The first authoritative Unearth result set is buffered in `20,000`-path chunks
  and published atomically. The picker therefore keeps the advertised count and
  then switches directly to the exact final count instead of visibly counting
  upward as rows arrive.
- Parallel search with `rayon`, retaining a bounded ranked prefix for interactive
  navigation instead of sorting the entire matching corpus. The match count remains
  exact even though only the best `256` results are retained in memory.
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
    ├── app.rs
    ├── config.rs
    ├── display.rs
    ├── lib.rs
    ├── main.rs
    ├── ranking.rs
    ├── search.rs
    ├── source.rs
    ├── state.rs
    ├── tests.rs
    └── ui.rs
```

- `src/main.rs`: Minimal binary entrypoint that delegates to the library crate.
- `src/lib.rs`: Crate modules, shared constants, allocator setup, and public run entrypoint.
- `src/app.rs`: Application orchestration, source worker startup, terminal event loop, and query editing.
- `src/config.rs`: CLI argument parsing and application configuration.
- `src/display.rs`: `LS_COLORS` parsing, path metadata styles, basename handling, and OSC-8 file URIs.
- `src/ranking.rs`: Bounded top-K ranking data structures and ordering logic.
- `src/search.rs`: Parallel query execution, cancellation checks, and match-index calculation.
- `src/source.rs`: Stdin/command ingestion, live refreshes, Unearth detection, and snapshot previews.
- `src/state.rs`: Shared application state and synchronization primitives.
- `src/ui.rs`: Terminal rendering and cleanup.
- `src/tests.rs`: Cross-module unit tests for ranking, matching, display, and Unearth source behavior.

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
- `--live-source`: refresh `--source` every 5 seconds and replace the candidate list. Unearth indexed sources repeat the watched-index-or-scan decision each time.
- `--refresh-source-once`: perform one authoritative initial source read and stop. For Unearth indexed sources this uses the watched index when clean and otherwise scans immediately.
- `--source-refresh-ms <N>` or `--source-refresh-ms=<N>`: set live source reload interval.
- `--source <command> [args...]`: launch a command and use its stdout as the candidate stream.

Note: header parsing is currently `--header=<text>` form.

## Keyboard Shortcuts
- `Enter`: accept selection.
- `Esc` or `Ctrl+C`: cancel.
- `Up` or `Ctrl+P`: move selection up.
- `Down` or `Ctrl+N`: move selection down.
- `Backspace`: delete one character.
- `Alt+Backspace`, `Ctrl+W`, `Ctrl+Backspace`, or `Ctrl+H`: delete previous segment up to `/` or space.

## Pipeline Order
1. Parse CLI flags.
2. Open `/dev/tty` for interactive input/output while preserving piped `stdin` or launching `--source`.
3. Load an available matching snapshot count and 128-path preview, then convert
   optimized Unearth `--index` source commands to `--index-if-watched`,
   preserving all filters and the requested root.
4. Reader thread buffers command output into chunk storage, then publishes the
   complete set atomically. Unearth queries its live index when a clean watcher
   covers the root or scans the filesystem when it does not.
5. Requested periodic source refreshes rerun the same authoritative command and
   atomically replace the picker candidates after ingestion.
6. Search thread recomputes matches when query/data versions change.
7. Render loop updates the TUI when state version changes.
8. On `Enter`, print the selected line and clean up terminal state.

## Implementation Notes
- Shared state uses fine-grained `Mutex` + `AtomicUsize` fields to reduce lock contention.
- Friz deliberately has no direct dependency on Unearth's SQLite schema.
  `--index-if-watched` is the authoritative candidate integration API; the
  stable snapshot header and first records provide only the startup preview.
- The UI tracks advertised source count separately from loaded record count.
  Empty-query navigation is bounded by loaded records, while the first frame can
  display the cached `total/total` count and preview paths immediately. The
  atomic source publish replaces both with authoritative current data.
- Search aborts stale work using atomic query version checks, including periodic
  checks while scanning large chunks.
- For non-empty queries, Friz keeps the best `256` ranked paths for rendering and
  selection. The header still reports the total number of matching paths; this
  bounded prefix is an intentional trade-off for responsive navigation on broad
  queries.
- Result ordering uses fuzzy-rank's exact-path pipeline: exact phrase,
  subphrase vector, exact coverage, ordered compound coverage, segment,
  position, caller score, insertions, depth, and path key. Source index resolves
  duplicate-path ties. Trailing path separators do not create empty basename
  components or increase ranked path depth.
- Rendering clears previous frame by tracked height to avoid progressive frame stacking.
