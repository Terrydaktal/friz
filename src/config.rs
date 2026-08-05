// 1. CLI ARGUMENT PARSER
use std::time::Duration;

use crate::display::{parse_ls_colors, LsColors};

#[derive(Clone)]
pub(crate) struct AppConfig {
    pub(crate) height_percent: Option<f32>,
    pub(crate) reverse: bool,
    pub(crate) header: Option<String>,
    pub(crate) hyperlinks: bool,
    pub(crate) highlight_match: bool,
    pub(crate) ls_colors: LsColors,
    pub(crate) source_command: Option<Vec<String>>,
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
        source_refresh: None,
        source_refresh_once: false,
    };
    let mut args = std::env::args().skip(1);

    while let Some(arg) = args.next() {
        if arg == "--reverse" {
            config.reverse = true;
        } else if arg.starts_with("--height=") {
            if let Some(val) = arg.strip_prefix("--height=") {
                if let Ok(pct) = val.trim_end_matches('%').parse::<f32>() {
                    config.height_percent = Some(pct / 100.0);
                }
            }
        } else if arg == "--height" {
            if let Some(val) = args.next() {
                if let Ok(pct) = val.trim_end_matches('%').parse::<f32>() {
                    config.height_percent = Some(pct / 100.0);
                }
            }
        } else if arg.starts_with("--header=") {
            config.header = Some(arg.strip_prefix("--header=").unwrap().to_string());
        } else if arg == "--hyperlink" {
            config.hyperlinks = true;
        } else if arg == "--highlight-match" || arg == "--match-red" {
            config.highlight_match = true;
        } else if arg == "--live-source" {
            config.source_refresh = Some(Duration::from_millis(5000));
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
