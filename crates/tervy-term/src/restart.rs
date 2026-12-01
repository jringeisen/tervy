//! Reset via Handler methods: DECSTR is ignored upstream and RIS erases history.
use crate::terminal::EventProxy;
use alacritty_terminal::vte::ansi::{
    Attr, CharsetIndex, Handler, NamedMode, NamedPrivateMode as Private, ScpCharPath,
    ScpUpdateMode, StandardCharset,
};
use alacritty_terminal::{
    grid::Dimensions,
    index::{Column, Line, Point},
    term::{Term, TermMode},
};

pub(crate) fn prepare(term: &mut Term<EventProxy>, separator: &str) {
    let alternate = if term.mode().contains(TermMode::ALT_SCREEN) {
        Some(term.bounds_to_string(
            Point::new(Line(0), Column(0)),
            Point::new(term.bottommost_line(), term.last_column()),
        ))
    } else {
        None
    };
    // Empty both keyboard stacks, since leaving alt swaps the stacks too.
    term.pop_keyboard_modes(u16::MAX);
    term.unset_private_mode(Private::SwapScreenAndSetRestoreCursor.into());
    term.pop_keyboard_modes(u16::MAX);
    term.set_private_mode(Private::SwapScreenAndSetRestoreCursor.into());
    term.pop_keyboard_modes(u16::MAX);
    term.unset_private_mode(Private::SwapScreenAndSetRestoreCursor.into());
    term.pop_keyboard_modes(u16::MAX);
    for mode in [
        Private::CursorKeys,
        Private::Origin,
        Private::ReportMouseClicks,
        Private::ReportCellMouseMotion,
        Private::ReportAllMouseMotion,
        Private::ReportFocusInOut,
        Private::Utf8Mouse,
        Private::SgrMouse,
        Private::BracketedPaste,
    ] {
        term.unset_private_mode(mode.into());
    }
    for mode in [
        Private::ShowCursor,
        Private::LineWrap,
        Private::AlternateScroll,
        Private::UrgencyHints,
    ] {
        term.set_private_mode(mode.into());
    }
    term.unset_mode(NamedMode::Insert.into());
    term.unset_mode(NamedMode::LineFeedNewLine.into());
    term.unset_keypad_application_mode();
    // DECSTBM homes the cursor; keep it after the old output instead, or the
    // separator and new process output overwrite the top of the screen.
    let cursor = term.grid().cursor.point;
    term.set_scrolling_region(1, None);
    term.goto(cursor.line.0, cursor.column.0);
    term.set_cursor_style(None);
    term.set_scp(ScpCharPath::LTR, ScpUpdateMode::ImplementationDependant);
    term.terminal_attribute(Attr::Reset);
    for charset in [
        CharsetIndex::G0,
        CharsetIndex::G1,
        CharsetIndex::G2,
        CharsetIndex::G3,
    ] {
        term.configure_charset(charset, StandardCharset::Ascii);
    }
    term.set_active_charset(CharsetIndex::G0);
    for color in 0..alacritty_terminal::term::color::COUNT {
        term.reset_color(color);
    }
    term.set_hyperlink(None);
    term.selection = None;
    if term.mode().contains(TermMode::VI) {
        term.toggle_vi_mode();
    }
    term.scroll_display(alacritty_terminal::grid::Scroll::Bottom);
    // Preserve the crashed alternate-screen text in primary history as well.
    // Use Handler::input for printable text, so a label cannot become an escape.
    append(term, "\n");
    if let Some(text) = alternate {
        append(term, text.trim_end());
        append(term, "\n");
    }
    append(term, separator);
    append(term, "\n");
}
fn append(term: &mut Term<EventProxy>, text: &str) {
    for ch in text.chars() {
        if ch == '\n' {
            term.carriage_return();
            term.linefeed();
        } else if !ch.is_control() {
            term.input(ch);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::Dimensions as Size;
    use alacritty_terminal::vte::ansi::Processor;

    #[test]
    fn separator_follows_old_output_instead_of_overwriting_the_top() {
        let (proxy, _events) = EventProxy::new();
        let mut term = Term::new(Default::default(), &Size::default(), proxy);
        let mut parser: Processor = Processor::new();
        let old: String = (0..40).map(|n| format!("line {n:02}\r\n")).collect();
        parser.advance(&mut term, old.as_bytes());
        prepare(&mut term, "── restarted ──");
        parser.advance(&mut term, b"NEW OUTPUT\r\n");
        let text = term.bounds_to_string(
            Point::new(term.topmost_line(), Column(0)),
            Point::new(term.bottommost_line(), term.last_column()),
        );
        let lines: Vec<_> = text.lines().map(str::trim_end).collect();
        for n in 0..40 {
            assert!(lines.contains(&format!("line {n:02}").as_str()), "{text}");
        }
        let separator = lines.iter().position(|l| *l == "── restarted ──").unwrap();
        assert!(lines[..separator].contains(&"line 39"), "{text}");
        assert_eq!(lines[separator + 1], "NEW OUTPUT", "{text}");
    }
}
