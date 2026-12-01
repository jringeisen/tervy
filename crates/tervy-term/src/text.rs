//! Plain text from the end of a terminal's history, for agents reading
//! process output. Soft-wrapped rows are rejoined into logical lines and the
//! scan walks backward from the bottom, so a short tail stays cheap under
//! the Term lock however long the scrollback is.
use crate::terminal::EventProxy;
use alacritty_terminal::grid::Dimensions as _;
use alacritty_terminal::index::{Column, Line};
use alacritty_terminal::term::Term;
use alacritty_terminal::term::cell::Flags;

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Tail {
    /// Oldest first.
    pub lines: Vec<String>,
    /// Older matching lines exist beyond `max_lines` or `max_bytes`.
    pub truncated: bool,
    /// A filtered scan stopped at FILTER_SCAN_LINES before reaching the top.
    pub scan_limited: bool,
}

/// A filter that matches nothing would otherwise scan all scrollback under
/// the Term lock (about 40 ms for 100k lines in release).
pub const FILTER_SCAN_LINES: usize = 20_000;

fn row_text(term: &Term<EventProxy>, line: Line, out: &mut String) {
    let row = &term.grid()[line];
    for column in 0..term.columns() {
        let cell = &row[Column(column)];
        if cell
            .flags
            .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
        {
            continue;
        }
        out.push(cell.c);
        if let Some(zero) = cell.zerowidth() {
            out.extend(zero.iter());
        }
    }
}

fn wraps(term: &Term<EventProxy>, line: Line) -> bool {
    term.grid()[line][term.last_column()]
        .flags
        .contains(Flags::WRAPLINE)
}

/// The last `max_lines` logical lines (those containing `filter`, compared
/// case-insensitively, when given), within `max_bytes` of text. Trailing
/// blank lines (the empty screen below the cursor) are skipped.
pub fn tail(
    term: &Term<EventProxy>,
    max_lines: usize,
    max_bytes: usize,
    filter: Option<&str>,
) -> Tail {
    let filter = filter.map(str::to_lowercase).filter(|f| !f.is_empty());
    let topmost = term.topmost_line();
    let mut row = term.bottommost_line();
    let mut lines = Vec::new();
    let mut bytes = 0;
    let mut truncated = false;
    let mut seen_text = false;
    let mut scanned = 0;
    let mut scan_limited = false;
    while row >= topmost {
        if filter.is_some() && scanned == FILTER_SCAN_LINES {
            scan_limited = true;
            break;
        }
        scanned += 1;
        let end = row;
        let mut start = row;
        while start > topmost && wraps(term, start - 1) {
            start -= 1;
        }
        row = start - 1;
        let mut text = String::new();
        let mut line = start;
        while line <= end {
            row_text(term, line, &mut text);
            line += 1;
        }
        let text = text.trim_end().to_owned();
        if !seen_text && text.is_empty() {
            continue;
        }
        seen_text = true;
        if filter
            .as_ref()
            .is_some_and(|filter| !text.to_lowercase().contains(filter))
        {
            continue;
        }
        if lines.len() == max_lines || bytes + text.len() + 1 > max_bytes {
            if lines.is_empty() && max_lines > 0 {
                // One line larger than the cap: keep its end, not nothing.
                let mut start = text.len().saturating_sub(max_bytes.saturating_sub(1));
                while !text.is_char_boundary(start) {
                    start += 1;
                }
                lines.push(text[start..].to_owned());
            }
            truncated = true;
            break;
        }
        bytes += text.len() + 1;
        lines.push(text);
    }
    lines.reverse();
    Tail {
        lines,
        truncated,
        scan_limited,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::Dimensions;
    use alacritty_terminal::vte::ansi::{Processor, StdSyncHandler};

    fn term(text: &str) -> Term<EventProxy> {
        let (proxy, _events) = EventProxy::new();
        let mut term = Term::new(Default::default(), &Dimensions::default(), proxy);
        Processor::<StdSyncHandler>::new().advance(&mut term, text.as_bytes());
        term
    }

    #[test]
    fn tail_reads_history_newest_last_and_skips_the_blank_screen() {
        let text: String = (0..300).map(|i| format!("line {i}\r\n")).collect();
        let term = term(&text);
        let tail = tail(&term, 3, 1 << 20, None);
        assert_eq!(tail.lines, ["line 297", "line 298", "line 299"]);
        assert!(tail.truncated);
        let all = super::tail(&term, 10_000, 1 << 20, None);
        assert_eq!(all.lines.len(), 300);
        assert!(!all.truncated);
        assert_eq!(all.lines[0], "line 0");
    }

    #[test]
    fn wrapped_rows_join_and_colors_are_stripped() {
        let columns = Dimensions::default().columns as usize;
        let long = "x".repeat(columns + 5);
        let term = term(&format!("\x1b[31mred\x1b[0m plain\r\n{long}\r\nend\r\n"));
        let tail = tail(&term, 10, 1 << 20, None);
        assert_eq!(tail.lines, ["red plain", long.as_str(), "end"]);
    }

    #[test]
    fn filter_is_case_insensitive_and_bytes_are_capped() {
        let text: String = (0..50)
            .map(|i| {
                if i % 10 == 0 {
                    format!("ERROR {i}\r\n")
                } else {
                    format!("ok {i}\r\n")
                }
            })
            .collect();
        let term = term(&text);
        let errors = tail(&term, 100, 1 << 20, Some("error"));
        assert_eq!(
            errors.lines,
            ["ERROR 0", "ERROR 10", "ERROR 20", "ERROR 30", "ERROR 40"]
        );
        assert!(!errors.truncated);
        let capped = tail(&term, 100, 20, None);
        assert_eq!(capped.lines, ["ok 47", "ok 48", "ok 49"]);
        assert!(capped.truncated);
        assert_eq!(tail(&term, 0, 1 << 20, None).lines.len(), 0);
    }

    #[test]
    fn oversized_line_returns_its_end_and_filters_stop_scanning() {
        let columns = Dimensions::default().columns as usize;
        let long = format!("{}é tail end", "x".repeat(columns * 3));
        let term = term(&format!("{long}\r\n"));
        let tail = tail(&term, 10, 12, None);
        // Last 11 bytes, starting on a char boundary ('é' is two bytes).
        assert_eq!(tail.lines, ["é tail end"]);
        let tail = super::tail(&term, 10, 11, None);
        assert_eq!(tail.lines, [" tail end"], "never splits 'é'");
        assert!(tail.truncated);
        let lines: String = (0..FILTER_SCAN_LINES + 10)
            .map(|i| format!("{i}\r\n"))
            .collect();
        let (proxy, _events) = EventProxy::new();
        let config = alacritty_terminal::term::Config {
            scrolling_history: FILTER_SCAN_LINES + 100,
            ..Default::default()
        };
        let mut big = Term::new(config, &Dimensions::default(), proxy);
        Processor::<StdSyncHandler>::new().advance(&mut big, lines.as_bytes());
        let none = super::tail(&big, 10, 1 << 20, Some("nomatch"));
        assert!(none.lines.is_empty() && none.scan_limited);
        assert!(!super::tail(&big, 10, 1 << 20, None).scan_limited);
    }
}
