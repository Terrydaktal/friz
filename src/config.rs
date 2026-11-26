use std::time::Duration;

#[derive(Clone)]
pub(crate) struct LsColors {
    pub(crate) patterns: Vec<(String, String)>,
    pub(crate) directory: String,
    pub(crate) symlink: String,
    pub(crate) executable: String,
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
            if !value
                .bytes()
                .all(|byte| byte.is_ascii_digit() || byte == b';')
            {
                continue;
            }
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

fn parse_height_percent(value: &str) -> Option<f32> {
    let percent = value.trim_end_matches('%').parse::<f32>().ok()?;
    percent
        .is_finite()
        .then(|| (percent / 100.0).clamp(0.0, 1.0))
}

#[derive(Clone)]
pub(crate) struct AppConfig {
    pub(crate) height_percent: Option<f32>,
    pub(crate) reverse: bool,
    pub(crate) header: Option<String>,
    pub(crate) hyperlinks: bool,
    pub(crate) highlight_match: bool,
    pub(crate) ls_colors: LsColors,
    pub(crate) source_command: Option<Vec<String>>,
    /// Force an Unearth source to use live traversal without its SQLite index.
    pub(crate) live_only: bool,
    pub(crate) source_refresh: Option<Duration>,
    pub(crate) source_refresh_once: bool,
}

pub(crate) fn parse_args() -> AppConfig {
    let mut config = AppConfig {
        height_percent: None,
        reverse: false,
        header: None,
        hyperlinks: false,
        highlight_match: false,
        ls_colors: parse_ls_colors(),
        source_command: None,
        live_only: false,
        source_refresh: None,
        source_refresh_once: false,
    };
    let mut args = std::env::args().skip(1);

    while let Some(arg) = args.next() {
        if arg == "--reverse" {
            config.reverse = true;
        } else if arg.starts_with("--height=") {
            if let Some(val) = arg.strip_prefix("--height=") {
                config.height_percent = parse_height_percent(val);
            }
        } else if arg == "--height" {
            if let Some(val) = args.next() {
                config.height_percent = parse_height_percent(&val);
            }
        } else if arg.starts_with("--header=") {
            config.header = Some(arg.strip_prefix("--header=").unwrap().to_string());
        } else if arg == "--hyperlink" {
            config.hyperlinks = true;
        } else if arg == "--highlight-match" || arg == "--match-red" {
            config.highlight_match = true;
        } else if arg == "--live-source" {
            config.source_refresh = Some(Duration::from_millis(5000));
        } else if arg == "--live-only" || arg == "--no-index" {
            config.live_only = true;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn height_percent_is_finite_and_bounded() {
        assert_eq!(parse_height_percent("40%"), Some(0.4));
        assert_eq!(parse_height_percent("150"), Some(1.0));
        assert_eq!(parse_height_percent("-10%"), Some(0.0));
        assert_eq!(parse_height_percent("NaN"), None);
    }
}
