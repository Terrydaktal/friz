use std::io::{self, Write};

use crossterm::{
    cursor, execute, queue,
    style::{self, Color},
    terminal::{self, ClearType, DisableLineWrap, EnableLineWrap},
};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};

use crate::config::{AppConfig, LsColors};
use crate::state::ViewSnapshot;

pub(crate) struct TerminalSession<W: Write> {
    output: W,
    rendered_height: usize,
    active: bool,
}

impl<W: Write> TerminalSession<W> {
    pub(crate) fn start(mut output: W) -> io::Result<Self> {
        terminal::enable_raw_mode()?;
        if let Err(error) = execute!(output, cursor::Hide, DisableLineWrap) {
            let _ = execute!(output, cursor::Show, EnableLineWrap);
            let _ = output.flush();
            let _ = terminal::disable_raw_mode();
            return Err(error);
        }
        if let Err(error) = output.flush() {
            let _ = execute!(output, cursor::Show, EnableLineWrap);
            let _ = terminal::disable_raw_mode();
            return Err(error);
        }
        Ok(Self {
            output,
            rendered_height: 0,
            active: true,
        })
    }

    pub(crate) fn render(&mut self, snapshot: &ViewSnapshot, config: &AppConfig) -> io::Result<()> {
        self.rendered_height =
            render_frame(&mut self.output, snapshot, self.rendered_height, config)?;
        Ok(())
    }

    pub(crate) fn restore(&mut self) -> io::Result<()> {
        if !self.active {
            return Ok(());
        }
        self.active = false;
        restore_terminal(&mut self.output, self.rendered_height)
    }
}

impl<W: Write> Drop for TerminalSession<W> {
    fn drop(&mut self) {
        if self.active {
            self.active = false;
            let _ = restore_terminal(&mut self.output, self.rendered_height);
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

fn ls_glob_matches(pattern: &str, text: &str) -> bool {
    if !pattern.contains('*') {
        return pattern == text;
    }
    let mut cursor = 0usize;
    let anchored_start = !pattern.starts_with('*');
    let anchored_end = !pattern.ends_with('*');
    let mut first_part = true;
    let mut last_part = None;
    for part in pattern.split('*') {
        if part.is_empty() {
            continue;
        }
        let Some(found) = text[cursor..].find(part) else {
            return false;
        };
        let start = cursor + found;
        if first_part && anchored_start && start != 0 {
            return false;
        }
        cursor = start + part.len();
        first_part = false;
        last_part = Some(part);
    }
    if anchored_end {
        last_part.is_some_and(|part| text.ends_with(part))
    } else {
        true
    }
}

struct PathDisplayStyle<'a> {
    color: Option<&'a str>,
    indicator: Option<char>,
}

fn ls_display_style<'a>(path: &str, colors: &'a LsColors) -> PathDisplayStyle<'a> {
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
        Some(colors.directory.as_str())
    } else if is_symlink {
        Some(colors.symlink.as_str())
    } else {
        let basename = path.rsplit('/').next().unwrap_or(path);
        colors
            .patterns
            .iter()
            .find(|(pattern, _)| ls_glob_matches(pattern, basename))
            .map(|(_, code)| code.as_str())
            .or_else(|| {
                indicator
                    .filter(|indicator| *indicator == '*')
                    .map(|_| colors.executable.as_str())
            })
    };

    PathDisplayStyle { color, indicator }
}

fn basename_start(path: &str) -> usize {
    path.trim_end_matches('/')
        .rfind('/')
        .map_or(0, |separator| separator + 1)
}

fn max_display_rows(
    terminal_height: usize,
    height_percent: Option<f32>,
    chrome_lines: usize,
) -> usize {
    let available_rows = terminal_height.saturating_sub(chrome_lines);
    match height_percent {
        Some(percent) => {
            let frame_rows = (terminal_height as f32 * percent).round() as usize;
            frame_rows
                .min(terminal_height)
                .saturating_sub(chrome_lines)
                .min(available_rows)
        }
        None => available_rows.min(15),
    }
}

fn write_sanitized<W: Write>(output: &mut W, text: &str) -> io::Result<()> {
    for character in text.chars() {
        write_sanitized_char(output, character)?;
    }
    Ok(())
}

fn write_sanitized_char<W: Write>(output: &mut W, character: char) -> io::Result<()> {
    if character.is_control() {
        write!(output, "{}", character.escape_default())
    } else {
        write!(output, "{}", character)
    }
}

fn render_frame<W: Write>(
    w: &mut W,
    snapshot: &ViewSnapshot,
    last_height: usize,
    config: &AppConfig,
) -> io::Result<usize> {
    let query = &snapshot.query;
    let selection_index = snapshot.selection_index;
    let matches = snapshot.matches.as_slice();
    let total_len = snapshot.total_len;
    let loaded_len = snapshot.loaded_len;
    let match_count = snapshot.match_count;
    let is_searching = snapshot.is_searching();
    let (_, term_height) = terminal::size()?;
    let header_lines = usize::from(config.header.is_some());
    let chrome_lines = 2 + header_lines;
    let max_display = max_display_rows(term_height as usize, config.height_percent, chrome_lines);

    let retained_results = if is_searching {
        matches.len()
    } else {
        loaded_len
    };
    let display_count = retained_results.min(max_display);
    let query_terms: Vec<String> = query
        .split_whitespace()
        .filter(|part| !part.is_empty())
        .map(|part| part.to_lowercase())
        .collect();

    let vertical_span = display_count + chrome_lines;

    // Clear previous frame
    queue!(w, cursor::MoveToColumn(0))?;
    if last_height > 0 {
        queue!(w, cursor::MoveUp(last_height as u16))?;
    }
    queue!(w, terminal::Clear(ClearType::FromCursorDown))?;

    let draw_match = |w: &mut W, i: usize| -> io::Result<()> {
        let (global_idx, char_indices) = if is_searching {
            let m = &matches[i];
            (m.index, m.indices.as_slice())
        } else {
            (i, &[] as &[usize])
        };

        let Some(line) = snapshot.line_at(global_idx) else {
            return Ok(());
        };
        let is_selected = i == selection_index;
        let has_basename_term = if query_terms.is_empty() {
            true
        } else {
            let trimmed = line.trim_end_matches('/');
            let tail = if trimmed.is_empty() {
                line
            } else {
                trimmed.rsplit('/').next().unwrap_or(trimmed)
            };
            let tail_lower = tail.to_lowercase();
            query_terms
                .iter()
                .any(|term| tail_lower.contains(term.as_str()))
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
        let display_style = ls_display_style(line, &config.ls_colors);
        let ls_code = display_style.color;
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
            if let Some(code) = ls_code.filter(|code| !code.is_empty()) {
                write!(w, "\x1b[{}m", code)?;
            }
        }
        for (char_idx, c) in line.char_indices() {
            if !leaf_started && char_idx >= leaf_start {
                leaf_started = true;
                if let Some(code) = ls_code.filter(|code| !code.is_empty()) {
                    write!(w, "\x1b[{}m", code)?;
                }
            }
            if config.highlight_match && char_indices.binary_search(&char_idx).is_ok() {
                queue!(w, style::SetForegroundColor(Color::Red))?;
                write_sanitized_char(w, c)?;
                if leaf_started {
                    if let Some(code) = ls_code.filter(|code| !code.is_empty()) {
                        write!(w, "\x1b[{}m", code)?;
                    } else {
                        queue!(w, style::SetForegroundColor(base_color))?;
                    }
                } else {
                    queue!(w, style::SetForegroundColor(base_color))?;
                }
            } else {
                write_sanitized_char(w, c)?;
            }
        }
        if config.hyperlinks {
            write!(w, "\x1b]8;;\x1b\\")?;
        }
        if let Some(indicator) = display_style.indicator {
            write!(w, "{}", indicator)?;
        }
        write!(w, "\r\n")?;
        queue!(w, style::SetAttribute(style::Attribute::Reset))?;
        queue!(w, style::ResetColor)?;
        Ok(())
    };

    let count_info = if is_searching {
        format!("{}/{}", match_count, total_len)
    } else {
        format!("{0}/{0}", total_len)
    };
    let info_width: usize = 30; // Fixed width for the count + dashes
    let dash_count = info_width.saturating_sub(count_info.len());
    let dashes: String = "─".repeat(dash_count);

    if config.reverse {
        write!(w, "> ")?;
        write_sanitized(w, query)?;
        write!(w, "\r\n")?;

        // Render Info Line (White count, Grey dashes)
        write!(w, "  ")?;
        queue!(w, style::SetForegroundColor(Color::White))?;
        write!(w, "{}", count_info)?;
        queue!(w, style::SetForegroundColor(Color::DarkGrey))?;
        write!(w, " {}\r\n", dashes)?;
        queue!(w, style::ResetColor)?;

        if let Some(header) = &config.header {
            queue!(w, style::SetForegroundColor(Color::Cyan))?;
            write!(w, "  ")?;
            write_sanitized(w, header)?;
            write!(w, "\r\n")?;
            queue!(w, style::ResetColor)?;
        }

        let start = if selection_index >= display_count {
            selection_index - display_count + 1
        } else {
            0
        };
        let end = (start + display_count).min(retained_results);
        for i in start..end {
            draw_match(w, i)?;
        }
    } else {
        let start = if selection_index >= display_count {
            selection_index - display_count + 1
        } else {
            0
        };
        let end = (start + display_count).min(retained_results);

        for i in (start..end).rev() {
            draw_match(w, i)?;
        }

        if let Some(header) = &config.header {
            queue!(w, style::SetForegroundColor(Color::Cyan))?;
            write!(w, "  ")?;
            write_sanitized(w, header)?;
            write!(w, "\r\n")?;
            queue!(w, style::ResetColor)?;
        }

        // Render Info Line (White count, Grey dashes)
        write!(w, "  ")?;
        queue!(w, style::SetForegroundColor(Color::White))?;
        write!(w, "{}", count_info)?;
        queue!(w, style::SetForegroundColor(Color::DarkGrey))?;
        write!(w, " {}\r\n", dashes)?;
        queue!(w, style::ResetColor)?;

        write!(w, "> ")?;
        write_sanitized(w, query)?;
    }

    w.flush()?;

    if config.reverse {
        Ok(vertical_span)
    } else {
        Ok(vertical_span - 1)
    }
}

fn restore_terminal<W: Write>(w: &mut W, last_height: usize) -> io::Result<()> {
    let output_result = (|| {
        queue!(w, cursor::MoveToColumn(0))?;
        if last_height > 0 {
            queue!(w, cursor::MoveUp(last_height as u16))?;
        }
        queue!(w, terminal::Clear(ClearType::FromCursorDown))?;
        queue!(w, cursor::Show, EnableLineWrap)?;
        w.flush()
    })();
    let raw_mode_result = terminal::disable_raw_mode();
    output_result.and(raw_mode_result)
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn ls_color_globs_match_without_allocating_pattern_parts() {
        assert!(ls_glob_matches("*.rs", "main.rs"));
        assert!(ls_glob_matches("foo*bar", "foo-middle-bar"));
        assert!(ls_glob_matches("*", "anything"));
        assert!(!ls_glob_matches("foo*bar", "prefix-foo-bar"));
        assert!(!ls_glob_matches("*.rs", "main.rs.bak"));
    }

    #[test]
    fn percentage_height_includes_prompt_info_and_header_rows() {
        assert_eq!(max_display_rows(50, Some(0.4), 3), 17);
        assert_eq!(max_display_rows(24, Some(1.0), 2), 22);
        assert_eq!(max_display_rows(10, None, 3), 7);
    }

    #[test]
    fn rendered_text_escapes_terminal_control_characters() {
        let mut output = Vec::new();
        write_sanitized(&mut output, "safe\x1b[2J\n").unwrap();
        assert_eq!(String::from_utf8(output).unwrap(), "safe\\u{1b}[2J\\n");
    }
}
