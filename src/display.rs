use std::os::unix::fs::{FileTypeExt, PermissionsExt};

#[derive(Clone)]
pub(crate) struct LsColors {
    pub(crate) patterns: Vec<(String, String)>,
    pub(crate) directory: String,
    pub(crate) symlink: String,
    pub(crate) executable: String,
}
pub(crate) fn file_uri(path: &str) -> String {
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

pub(crate) fn parse_ls_colors() -> LsColors {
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

pub(crate) struct PathDisplayStyle {
    pub(crate) color: Option<String>,
    pub(crate) indicator: Option<char>,
}

pub(crate) fn ls_display_style(path: &str, colors: &LsColors) -> PathDisplayStyle {
    let is_trailing_directory = path.ends_with('/');
    let metadata = if is_trailing_directory {
        None
    } else {
        std::fs::symlink_metadata(path).ok()
    };
    let file_type = metadata.as_ref().map(std::fs::Metadata::file_type);
    let is_symlink = file_type.is_some_and(|value| value.is_symlink());
    let is_directory = is_trailing_directory || file_type.is_some_and(|value| value.is_dir());
    let indicator = if is_symlink {
        Some('@')
    } else if is_directory && !is_trailing_directory {
        Some('/')
    } else if file_type.is_some_and(|value| value.is_fifo()) {
        Some('|')
    } else if file_type.is_some_and(|value| value.is_socket()) {
        Some('=')
    } else if file_type.is_some_and(|value| value.is_block_device()) {
        Some('#')
    } else if file_type.is_some_and(|value| value.is_char_device()) {
        Some('%')
    } else if metadata
        .as_ref()
        .is_some_and(|value| value.permissions().mode() & 0o111 != 0)
    {
        Some('*')
    } else {
        None
    };

    let color = if is_trailing_directory || is_directory {
        Some(colors.directory.clone())
    } else if is_symlink {
        Some(colors.symlink.clone())
    } else {
        let basename = path.rsplit('/').next().unwrap_or(path);
        colors
            .patterns
            .iter()
            .find(|(pattern, _)| ls_glob_matches(pattern, basename))
            .map(|(_, code)| code.clone())
            .or_else(|| {
                indicator
                    .filter(|indicator| *indicator == '*')
                    .map(|_| colors.executable.clone())
            })
    };

    PathDisplayStyle { color, indicator }
}

pub(crate) fn basename_start(path: &str) -> usize {
    path.trim_end_matches('/')
        .rfind('/')
        .map_or(0, |separator| separator + 1)
}
