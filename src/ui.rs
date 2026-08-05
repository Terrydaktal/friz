use std::io::{self, Write};
use std::sync::Arc;

use crossterm::{
    cursor, queue,
    style::{self, Color},
    terminal::{self, ClearType, EnableLineWrap},
};
use frizbee::MatchIndices;

use crate::config::AppConfig;
use crate::display::{basename_start, file_uri, ls_display_style};
use crate::source::line_at_global_index;

// 6. BI-DIRECTIONAL LAYOUT RENDERER
pub(crate) fn render<W: Write>(
    w: &mut W,
    query: &str,
    selection_index: usize,
    matches: &[MatchIndices],
    chunks: &[Arc<Vec<String>>],
    total_len: usize,
    loaded_len: usize,
    match_count: usize,
    last_height: usize,
    config: &AppConfig,
) -> io::Result<usize> {
    let (_, term_height) = terminal::size()?;
    let max_display = if let Some(pct) = config.height_percent {
        (term_height as f32 * pct).round() as usize
    } else {
        (term_height as usize).saturating_sub(2).min(15)
    };

    let retained_results = if query.is_empty() {
        loaded_len
    } else {
        matches.len()
    };
    let display_count = retained_results.min(max_display);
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
        let display_style = ls_display_style(line, &config.ls_colors);
        let ls_code = display_style.color.as_deref();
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
            if config.highlight_match && char_indices.contains(&char_idx) {
                queue!(w, style::SetForegroundColor(Color::Red))?;
                write!(w, "{}", c)?;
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
                write!(w, "{}", c)?;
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

    let count_info = if query.is_empty() {
        format!("{0}/{0}", total_len)
    } else {
        format!("{}/{}", match_count, total_len)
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

pub(crate) fn cleanup<W: Write>(w: &mut W, last_height: usize) -> io::Result<()> {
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
