//! Find in scrollback. Plain text by default (escaped), smart case like
//! Alacritty: a query with an uppercase letter is case sensitive.
//!
//! Grid points move as output scrolls history, so the focused match is
//! anchored to the grid's scrolled-line count (which keeps counting once
//! scrollback is full), shifted on use and re-verified; a match that no
//! longer holds its text (cleared, trimmed, reflowed) is dropped.
use crate::terminal::EventProxy;
use alacritty_terminal::grid::{Dimensions as _, Scroll};
use alacritty_terminal::index::{Boundary, Column, Direction, Line, Point, Side};
use alacritty_terminal::term::Term;
use alacritty_terminal::term::search::{Match, RegexIter, RegexSearch};

/// Counting stops here; the UI shows "1000+".
pub const COUNT_CAP: usize = 1000;
/// Wrapped matches can start above or end below the viewport.
const VIEW_MARGIN: i32 = 4;

pub struct Search {
    regex: RegexSearch,
    focused: Option<(Match, u64)>,
    pub count: usize,
    pub index: Option<usize>,
}

impl Search {
    pub fn new(query: &str, regex: bool) -> Result<Self, String> {
        if query.is_empty() {
            return Err("Empty query".into());
        }
        let pattern = if regex {
            query.to_owned()
        } else {
            escape(query)
        };
        let regex = RegexSearch::new(&pattern).map_err(|_| "Invalid regular expression")?;
        Ok(Self {
            regex,
            focused: None,
            count: 0,
            index: None,
        })
    }

    /// The focused match in current grid coordinates, if it still holds.
    pub fn focused(&mut self, term: &Term<EventProxy>) -> Option<Match> {
        let (found, history) = self.focused.clone()?;
        // A full reset rebuilds the grid and restarts the counter.
        let Some(shift) = term.grid().scrolled_lines().checked_sub(history) else {
            self.focused = None;
            self.index = None;
            return None;
        };
        let shift = shift.min(i32::MAX as u64) as i32;
        let start = Point::new(found.start().line - shift, found.start().column);
        let end = Point::new(found.end().line - shift, found.end().column);
        let topmost = term.topmost_line();
        // Out-of-grid points panic in alacritty, e.g. after Cmd-K clears history.
        let valid = start.line >= topmost
            && end.line <= term.bottommost_line()
            && start.column <= term.last_column()
            && end.column <= term.last_column()
            && self
                .regex_at(term, start, end)
                .is_some_and(|m| m == (start..=end));
        if valid {
            self.focused = Some((start..=end, term.grid().scrolled_lines()));
            Some(start..=end)
        } else {
            self.focused = None;
            self.index = None;
            None
        }
    }

    fn regex_at(&mut self, term: &Term<EventProxy>, start: Point, end: Point) -> Option<Match> {
        let limit = Point::new(end.line, term.last_column());
        term.regex_search_right(&mut self.regex, start, limit)
            .filter(|m| *m.start() == start)
    }

    /// Focus the next match (`forward`: toward newer output). With no focused
    /// match, start from the bottom of the viewport going back, or the top
    /// going forward. Scrolls the view so the match is visible.
    pub fn step(&mut self, term: &mut Term<EventProxy>, forward: bool) -> Option<Match> {
        let offset = term.grid().display_offset() as i32;
        let origin = match self.focused(term) {
            // The origin is inclusive; step one cell past the focused match.
            Some(found) if forward => found.end().add(&*term, Boundary::Grid, 1),
            Some(found) => found.start().sub(&*term, Boundary::Grid, 1),
            None if forward => Point::new(Line(-offset), Column(0)),
            None => Point::new(
                Line(term.screen_lines() as i32 - 1 - offset),
                term.last_column(),
            ),
        };
        let (direction, side) = if forward {
            (Direction::Right, Side::Left)
        } else {
            (Direction::Left, Side::Right)
        };
        let found = term.search_next(&mut self.regex, origin, direction, side, None)?;
        self.focused = Some((found.clone(), term.grid().scrolled_lines()));
        reveal(term, &found);
        self.recount(term);
        Some(found)
    }

    /// Count matches from the newest output backward, stopping at
    /// COUNT_CAP, and locate the focused one. `index` 0 is the newest match;
    /// a focused match beyond the cap has no index. Runs on query changes
    /// and navigation, never per frame.
    pub fn recount(&mut self, term: &Term<EventProxy>) {
        let focused = self.focused(term);
        let start = Point::new(term.bottommost_line(), term.last_column());
        let end = Point::new(term.topmost_line(), Column(0));
        let mut count = 0;
        let mut index = None;
        for found in RegexIter::new(start, end, Direction::Left, term, &mut self.regex) {
            if focused.as_ref() == Some(&found) {
                index = Some(count);
            }
            count += 1;
            if count >= COUNT_CAP {
                break;
            }
        }
        self.count = count;
        self.index = index;
    }

    /// Matches touching the viewport, for highlighting this frame.
    pub fn visible(&mut self, term: &Term<EventProxy>) -> Vec<Match> {
        let offset = term.grid().display_offset() as i32;
        let top = (-offset - VIEW_MARGIN).max(term.topmost_line().0);
        let bottom =
            (term.screen_lines() as i32 - 1 - offset + VIEW_MARGIN).min(term.bottommost_line().0);
        let start = Point::new(Line(top), Column(0));
        let end = Point::new(Line(bottom), term.last_column());
        RegexIter::new(start, end, Direction::Right, term, &mut self.regex)
            .take(512)
            .collect()
    }
}

/// Scroll the display just enough to show the match's first line.
fn reveal(term: &mut Term<EventProxy>, found: &Match) {
    let offset = term.grid().display_offset() as i32;
    let line = found.start().line.0;
    let top = -offset;
    let bottom = top + term.screen_lines() as i32 - 1;
    if line < top || line > bottom {
        // Center the match line when jumping.
        let target = (term.screen_lines() as i32 / 2 - line).max(0);
        term.scroll_display(Scroll::Delta(target - offset));
    }
}

/// regex-syntax's meta characters, escaped so a plain query matches literally.
fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if r"\.+*?()|[]{}^$#&-~".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// Highlights passed into a snapshot.
#[derive(Default)]
pub struct Highlights {
    pub matches: Vec<Match>,
    pub focused: Option<Match>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::Dimensions;
    use alacritty_terminal::vte::ansi::Processor;

    fn term(text: &str) -> Term<EventProxy> {
        let (proxy, _events) = EventProxy::new();
        let mut term = Term::new(Default::default(), &Dimensions::default(), proxy);
        Processor::<alacritty_terminal::vte::ansi::StdSyncHandler>::new()
            .advance(&mut term, text.as_bytes());
        term
    }

    fn lines(n: usize, marker: impl Fn(usize) -> bool) -> String {
        (0..n)
            .map(|i| {
                if marker(i) {
                    format!("line {i} needle.x\r\n")
                } else {
                    format!("line {i}\r\n")
                }
            })
            .collect()
    }

    #[test]
    fn plain_queries_are_literal_and_smart_case() {
        let mut term = term("a.b axb A.B\r\n");
        let mut search = Search::new("a.b", false).unwrap();
        search.recount(&term);
        assert_eq!(
            search.count, 2,
            "lowercase is case-insensitive, dot is literal"
        );
        let mut search = Search::new("A.B", false).unwrap();
        search.recount(&term);
        assert_eq!(search.count, 1);
        let mut search = Search::new("a.b", true).unwrap();
        search.recount(&term);
        assert_eq!(search.count, 3);
        assert!(Search::new("(", true).is_err());
        assert!(Search::new("", false).is_err());
        assert!(search.step(&mut term, false).is_some());
    }

    #[test]
    fn steps_through_scrollback_newest_first_and_scrolls_into_view() {
        let mut term = term(&lines(200, |i| i % 50 == 10));
        let mut search = Search::new("needle", false).unwrap();
        search.recount(&term);
        assert_eq!(search.count, 4);
        let mut seen = Vec::new();
        for _ in 0..4 {
            let found = search.step(&mut term, false).unwrap();
            let offset = term.grid().display_offset() as i32;
            let line = found.start().line.0;
            assert!(line >= -offset && line < term.screen_lines() as i32 - offset);
            seen.push(search.index.unwrap());
        }
        assert_eq!(seen, [0, 1, 2, 3], "numbered from the newest");
        // Wraps around from the oldest to the newest match, and back.
        search.step(&mut term, false).unwrap();
        assert_eq!(search.index, Some(0));
        search.step(&mut term, true).unwrap();
        assert_eq!(search.index, Some(3));
        assert!(!search.visible(&term).is_empty());
    }

    #[test]
    fn focused_match_survives_new_output_and_drops_when_trimmed() {
        let mut term = term(&lines(100, |i| i == 50));
        let mut search = Search::new("needle", false).unwrap();
        let found = search.step(&mut term, false).unwrap();
        let mut parser = Processor::<alacritty_terminal::vte::ansi::StdSyncHandler>::new();
        parser.advance(&mut term, lines(30, |_| false).as_bytes());
        let moved = search.focused(&term).unwrap();
        assert_eq!(moved.start().line.0, found.start().line.0 - 30);
        // Clearing history removes the text; the stale anchor must not survive.
        term.grid_mut().clear_history();
        assert!(search.focused(&term).is_none());
    }

    fn small_term(history: usize, text: &str) -> Term<EventProxy> {
        let (proxy, _events) = EventProxy::new();
        let config = alacritty_terminal::term::Config {
            scrolling_history: history,
            ..Default::default()
        };
        let mut term = Term::new(config, &Dimensions::default(), proxy);
        Processor::<alacritty_terminal::vte::ansi::StdSyncHandler>::new()
            .advance(&mut term, text.as_bytes());
        term
    }

    #[test]
    fn focused_match_tracks_output_after_scrollback_is_full() {
        let mut term = small_term(50, &lines(120, |i| i == 100));
        assert_eq!(term.history_size(), 50, "scrollback is full");
        let mut search = Search::new("needle", false).unwrap();
        let found = search.step(&mut term, false).unwrap();
        let mut parser = Processor::<alacritty_terminal::vte::ansi::StdSyncHandler>::new();
        parser.advance(&mut term, lines(5, |_| false).as_bytes());
        assert_eq!(term.history_size(), 50);
        let moved = search
            .focused(&term)
            .expect("match kept across full-history output");
        assert_eq!(moved.start().line.0, found.start().line.0 - 5);
        // Enough output pushes it out of scrollback entirely.
        parser.advance(&mut term, lines(200, |_| false).as_bytes());
        assert!(search.focused(&term).is_none());
        assert!(search.step(&mut term, false).is_none());
    }

    #[test]
    fn resize_and_reset_never_panic_and_drop_stale_anchor() {
        let mut term = term(&format!("{}needle\r\n", " ".repeat(70)));
        let mut search = Search::new("needle", false).unwrap();
        search.step(&mut term, false).unwrap();
        term.resize(Dimensions {
            columns: 20,
            ..Dimensions::default()
        });
        let _ = search.focused(&term);
        search.recount(&term);
        let _ = search.visible(&term);
        let _ = search.step(&mut term, true);
        let mut parser = Processor::<alacritty_terminal::vte::ansi::StdSyncHandler>::new();
        parser.advance(&mut term, b"\x1bc");
        let _ = search.focused(&term);
        let _ = search.step(&mut term, false);
    }

    #[test]
    fn count_is_capped_even_with_a_focused_match() {
        let mut term = small_term(5000, &"aaaa\r\n".repeat(400));
        let mut search = Search::new("a", false).unwrap();
        search.step(&mut term, false).unwrap();
        assert_eq!(search.count, COUNT_CAP);
        assert_eq!(search.index, Some(0));
    }

    #[test]
    fn matches_across_wrapped_lines() {
        let long = format!(
            "{}needle\r\n",
            "x".repeat(Dimensions::default().columns as usize - 3)
        );
        let mut term = term(&long);
        let mut search = Search::new("needle", false).unwrap();
        let found = search.step(&mut term, false).unwrap();
        assert_ne!(found.start().line, found.end().line);
        assert_eq!(search.count, 1);
    }

    #[test]
    fn snapshot_highlights_focused_and_other_matches() {
        use crate::snapshot::{Palette, RenderSnapshot};
        let mut term = term("foo bar foo\r\n");
        let mut search = Search::new("foo", false).unwrap();
        let focused = search.step(&mut term, false).unwrap();
        assert_eq!(
            focused.start().column,
            Column(8),
            "nearest match is the last one"
        );
        let palette = Palette::default();
        let highlights = Highlights {
            matches: search.visible(&term),
            focused: search.focused(&term),
        };
        let snap = RenderSnapshot::from_term_with(&term, &palette, &highlights);
        let bg = |column: usize| {
            snap.backgrounds
                .iter()
                .find(|b| b.row == 0 && column >= b.column && column < b.column + b.cells)
                .unwrap()
                .color
        };
        assert_eq!(bg(8), palette.ansi[3]);
        assert_ne!(bg(0), palette.background);
        assert_ne!(bg(0), palette.ansi[3]);
        assert_eq!(bg(4), palette.background);
    }
}
