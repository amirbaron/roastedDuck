//! The text of the terminal's progress bar.

use std::fmt::Write as _;

/// The width and characters of the bar (`ProgressBarDisplayInfo`).
const PROGRESS_BAR_WIDTH: usize = 38;
const PROGRESS_EMPTY: &str = " ";
const PROGRESS_BLOCK: &str = "█";
const PROGRESS_START: &str = "▕";
const PROGRESS_END: &str = "▏";
/// `UnicodeBar::PartialBlocks`.
const PARTIAL_BLOCKS: [&str; 8] = [" ", "▏", "▎", "▍", "▌", "▋", "▊", "▉"];

/// `TerminalProgressBarDisplay::FormatProgressBar`.
pub fn format_progress_bar(percentage: i32) -> String {
    let blocks_to_draw = PROGRESS_BAR_WIDTH as f64 * (f64::from(percentage) / 100.0);
    let full_blocks = blocks_to_draw as usize;
    let mut result = String::from(PROGRESS_START);
    let mut i = 0;
    while i < full_blocks {
        result.push_str(PROGRESS_BLOCK);
        i += 1;
    }
    if i < PROGRESS_BAR_WIDTH {
        // A partial block for the remainder.
        let index = ((blocks_to_draw - full_blocks as f64) * PARTIAL_BLOCKS.len() as f64) as usize;
        result.push_str(PARTIAL_BLOCKS[index.min(PARTIAL_BLOCKS.len() - 1)]);
        i += 1;
    }
    while i < PROGRESS_BAR_WIDTH {
        result.push_str(PROGRESS_EMPTY);
        i += 1;
    }
    result.push_str(PROGRESS_END);
    result
}

/// `TerminalProgressBarDisplay::FormatETA`: the time remaining (or elapsed), padded to a
/// constant width.
#[allow(
    clippy::float_cmp,
    reason = "`INT_MAX` seconds is DuckDB's marker of an unknown time"
)]
pub fn format_eta(seconds: f64, elapsed: bool) -> String {
    const RENDER_SIZE: usize = 26;
    if seconds < 0.0 || seconds == 2_147_483_647.0 || (!elapsed && seconds > 3600.0 * 99.0) {
        // Unknown: render nothing.
        return " ".repeat(RENDER_SIZE);
    }
    let total_centiseconds = (seconds * 100.0).round() as u64;
    let total_seconds = total_centiseconds / 100;
    let centiseconds = total_centiseconds % 100;
    let hours = total_seconds / 3600;
    let minutes = (total_seconds % 3600) / 60;
    let secs = total_seconds % 60;
    let mut result = String::from("(");
    if elapsed {
        let _ = write!(
            result,
            "{hours:02}:{minutes:02}:{secs:02}.{centiseconds:02} elapsed"
        );
    } else {
        if hours == 0 && minutes == 0 && secs == 0 {
            result += "<1 second";
        } else if hours == 0 && minutes == 0 {
            let _ = write!(result, "~{secs} second{}", if secs > 1 { "s" } else { "" });
        } else if hours == 0 {
            let minute_fraction = (secs as f64 / 60.0 * 10.0) as u32;
            let _ = write!(result, "~{minutes}.{minute_fraction} minutes");
        } else {
            let hour_fraction = (minutes as f64 / 60.0 * 10.0) as u32;
            let _ = write!(result, "~{hours}.{hour_fraction} hours");
        }
        result += " remaining";
    }
    result.push(')');
    if result.len() < RENDER_SIZE {
        result += &" ".repeat(RENDER_SIZE - result.len());
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eta() {
        assert_eq!(format_eta(0.2, false), "(<1 second remaining)     ");
        assert_eq!(format_eta(75.0, false), "(~1.2 minutes remaining)  ");
        assert_eq!(format_eta(3.5, true), "(00:00:03.50 elapsed)     ");
        assert_eq!(format_progress_bar(100).chars().count(), PROGRESS_BAR_WIDTH + 2);
    }
}
