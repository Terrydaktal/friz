# friz

`friz` is a fast interactive line selector for shell pipelines.
It reads candidate lines from `stdin`, uses `/dev/tty` for interaction, and prints the selected line to `stdout`.

## Current Behavior
- Case-insensitive exact path matching and ranking through
  `fuzzy_rank::path::literal::bulk`.
- Query terms match literally in path order. Compact terms can reconstruct
  ordered path tokens, so `geminipackages` matches `gemini-cli/packages`.
- Progressive ingestion of large inputs in `20,000`-line chunks.
- Optional `--source` mode that launches a command and reads its stdout.
- Optional `--highlight-match`/`--match-red` rendering for visible query matches.
  Highlight offsets remain correct for Unicode case folding.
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
- `--live-only` (alias: `--no-index`) rewrites an Unearth `--source` command to
  `--live`, removes indexed-source optimisation, and guarantees that Friz's
  phone/Termux source path does not create or read SQLite databases. Desktop
  indexed mode remains unchanged when this option is omitted.
- Friz does not inspect watcher tables, SQLite, manifests, or deltas. For `-H`
  sources it validates and loads the complete versioned Unearth snapshot before
  accepting input, so the first query searches a complete cached generation.
  File and directory filters skip excluded snapshot rows without allocating path strings.
  Unearth exclusively owns watcher coverage and persistence policy; its
  watched-index query or fallback scan remains the authoritative candidate
  source and atomically replaces stale snapshot data.
- The first authoritative Unearth result set is buffered in `20,000`-path chunks
  and published atomically. The picker therefore keeps the advertised count and
  then switches directly to the exact final count instead of visibly counting
  upward as rows arrive.
- Parallel search with `rayon`, retaining a bounded ranked prefix for interactive
  navigation instead of sorting the entire matching corpus. The match count remains
  exact even though only the best `256` results are retained in memory.
- Source records prepare their normalized path and depth once. Friz ranks paths
  with `fuzzy_rank::path::literal::bulk`. Query extensions reuse a conservative
  candidate set that includes partial compounds which can become matches on the
  next keystroke. For an unchanged query, an append scans the new chunks and
  merges their counts and top results with the previous search.
- Authoritative source chunks are prepared in parallel before their atomic
  publication, so normalization of a multi-million-path refresh does not become
  a serial preview-to-full-result delay.
- In-place terminal rendering with both default and `--reverse` layouts.
- Control characters in paths, headers, and queries are escaped before display
  so candidate text cannot inject terminal commands. The original selected line
  is still printed unchanged.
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
    ├── lib.rs
    ├── main.rs
    ├── search.rs
    ├── source.rs
    ├── state.rs
    └── ui.rs
```

- `src/main.rs`: Minimal binary entrypoint that delegates to the library crate.
- `src/lib.rs`: Crate modules, allocator setup, and public run entrypoint.
- `src/app.rs`: Application orchestration, source worker startup, terminal event loop, and input routing.
- `src/config.rs`: CLI argument parsing, application configuration, and `LS_COLORS` settings.
- `src/search.rs`: Parallel query execution, bounded top-K ranking, cancellation checks, and match-index calculation.
- `src/source.rs`: Stdin/command ingestion, live refreshes, Unearth detection, and complete snapshot loading.
- `src/state.rs`: Coherent shared state, query editing, selection, and versioned render/search snapshots.
- `src/ui.rs`: Terminal lifecycle, bounded layout, safe path rendering, metadata styling, `LS_COLORS`, and OSC-8 links.

Tests are colocated with their implementation modules under `#[cfg(test)]` blocks.

## Installation

```bash
cargo build --release
ln -sfn "$PWD/target/release/friz" "$HOME/.local/bin/friz"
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
friz --reverse --refresh-source-once --live-only --header="Select path" --source unearth --index "*" -d -H --color=never /sdcard/Android/data
friz --reverse --highlight-match --hyperlink --source unearth --index "*" -d -H --color=never /mnt/data
```

## CLI Options
- `--reverse`: top-down layout (prompt first, results below).
- `--height <N>` or `--height=<N>`: total menu height as a percentage of terminal height (`40` and `40%` are both accepted). Values are clamped to `0`–`100`, and the prompt, count, and optional header are included in the height.
- `--header=<text>`: optional header line.
- `--highlight-match` or `--match-red`: color query-matched characters red in visible rows.
- `--hyperlink`: wrap visible absolute paths in terminal OSC-8 `file://` hyperlinks.
- `--live-source`: refresh `--source` every 5 seconds and replace the candidate list. Unearth indexed sources repeat the watched-index-or-scan decision each time.
- `--refresh-source-once`: perform one authoritative initial source read and stop. It takes precedence if combined with a periodic refresh option. For Unearth indexed sources this uses the watched index when clean and otherwise scans immediately.
- `--source-refresh-ms <N>` or `--source-refresh-ms=<N>`: set live source reload interval.
- `--live-only` or `--no-index`: force an Unearth source to use live traversal
  and suppress SQLite/index access. Intended for standalone Android builds.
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
3. Validate and load an available matching snapshot in full. In normal desktop
   mode, convert optimized Unearth `--index` source commands to
   `--index-if-watched`; with `--live-only`, rewrite them to `--live` and use
   ordinary filesystem traversal instead.
4. Reader thread buffers command output in `source.rs` into chunk storage, then publishes the
   complete set atomically. Unearth queries its live index when a clean watcher
   covers the root or scans the filesystem when it does not.
5. Requested periodic source refreshes rerun the same authoritative command and
   atomically replace the picker candidates after ingestion.
6. Search thread builds one `BulkQuery`, narrows a compatible cached candidate
   set when possible, applies the cheap candidate gate, and computes full bulk
   ranks only for surviving paths.
7. Render loop updates the TUI when state version changes.
8. On `Enter`, print the selected line and clean up terminal state.

## Implementation Notes
- UI-visible state is protected by one short-held mutex so paths, matches, counts,
  and selection are captured as one coherent generation. Atomic UI and search
  versions retain lock-free repaint checks and hot-loop cancellation.
- Friz deliberately has no direct dependency on Unearth's SQLite schema.
  `--index-if-watched` is the authoritative candidate integration API; the
  stable snapshot provides a complete initial cached generation.
- The UI tracks advertised source count separately from loaded record count.
  A snapshot is published only after all advertised records validate, while the
  atomic authoritative source publish replaces both paths and counts with current
  data.
- Search aborts stale work using atomic generation checks, including periodic
  checks while scanning large chunks. Source replacement invalidates old matches
  before new paths become selectable.
- For non-empty queries, Friz keeps the best `256` ranked paths for rendering and
  selection. The header still reports the total number of matching paths; this
  bounded prefix is an intentional trade-off for responsive navigation on broad
  queries.
- Result ordering uses fuzzy-rank's exact-path pipeline: exact phrase,
  subphrase vector, exact coverage, ordered compound coverage, segment,
  position, caller score, insertions, depth, and path key. Source index resolves
  duplicate-path ties. Trailing path separators do not create empty basename
  components or increase ranked path depth.
- A terminal-session guard restores raw mode, cursor visibility, and line wrapping
  on normal exits and I/O errors. Rendering clears the previous frame by tracked
  height to avoid progressive frame stacking.
- Snapshot decoding validates root and path lengths before allocation; failed
  periodic source commands leave the last successful candidate set in place.
