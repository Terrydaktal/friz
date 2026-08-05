use crate::display::{ls_display_style, LsColors};
use crate::ranking::{RankedMatch, RankedTopK};
use crate::search::match_indices;
use crate::source::{
    detect_unearth_index_source, read_unearth_snapshot_preview, watched_unearth_command,
    UnearthIndexSource,
};
use crate::UNEARTH_INDEX_SNAPSHOT_MAGIC;
use fuzzy_rank::path::bulk;

#[test]
fn ranked_top_k_matches_the_full_sort_prefix() {
    let paths = [
        "/home/applications",
        "/home/app",
        "/home/projects/app",
        "/home/applicationlauncher",
    ];
    let keywords = vec!["app".to_string()];

    let mut fully_sorted = paths
        .iter()
        .enumerate()
        .filter_map(|(index, path)| {
            bulk::exact_match(path, &keywords, 0.0).map(|rank| RankedMatch {
                rank,
                index: index as u32,
            })
        })
        .collect::<Vec<_>>();
    fully_sorted.sort_unstable_by(|left, right| left.compare(right));

    let mut top = RankedTopK::new(2);
    for (index, path) in paths.iter().enumerate() {
        if let Some(rank) = bulk::exact_match(path, &keywords, 0.0) {
            top.push(RankedMatch {
                rank,
                index: index as u32,
            });
        }
    }

    let actual = top
        .into_sorted()
        .into_iter()
        .map(|matched| matched.index)
        .collect::<Vec<_>>();
    let expected = fully_sorted
        .into_iter()
        .take(2)
        .map(|matched| matched.index)
        .collect::<Vec<_>>();

    assert_eq!(actual, expected);
}

#[test]
fn match_indices_are_calculated_for_selected_results_only() {
    let terms = vec!["app".to_string(), "launch".to_string()];
    assert_eq!(
        match_indices("applicationlauncher", &terms),
        vec![0, 1, 2, 11, 12, 13, 14, 15, 16]
    );
}

#[test]
fn display_style_classifies_directories_and_executables() {
    let colors = LsColors {
        patterns: Vec::new(),
        directory: "directory".to_string(),
        symlink: "symlink".to_string(),
        executable: "executable".to_string(),
    };
    let temporary_directory = std::env::temp_dir().join(".");
    let temporary_directory = temporary_directory.to_string_lossy();
    assert_eq!(
        ls_display_style(&temporary_directory, &colors).indicator,
        Some('/')
    );
    assert_eq!(
        ls_display_style("/tmp/", &colors).indicator,
        None,
        "an existing trailing separator is already the directory marker"
    );

    let executable = std::env::current_exe().expect("current test executable");
    assert_eq!(
        ls_display_style(executable.to_string_lossy().as_ref(), &colors).indicator,
        Some('*')
    );
}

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
fn snapshot_header_provides_the_requested_type_count() {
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
    snapshot.extend_from_slice(&30u64.to_le_bytes());
    snapshot.extend_from_slice(&20u64.to_le_bytes());
    snapshot.extend_from_slice(&10u64.to_le_bytes());
    snapshot.push(0);
    snapshot.extend_from_slice(&17u32.to_le_bytes());
    snapshot.extend_from_slice(b"/example/file.txt");
    snapshot.push(1);
    snapshot.extend_from_slice(&13u32.to_le_bytes());
    snapshot.extend_from_slice(b"/example/dir/");

    let preview = read_unearth_snapshot_preview(&snapshot[..], &source).expect("snapshot preview");
    assert_eq!(preview.total_len, 10);
    assert_eq!(preview.paths, ["/example/dir/"]);
}
