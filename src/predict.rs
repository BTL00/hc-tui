//! Predictive local echo, in the spirit of mosh: printable keys typed into the
//! active terminal are drawn at once (underlined) and dropped as soon as the
//! program's own echo shows the same character, or when anything suggests the
//! guess was wrong (control keys, cursor jumps, timeouts).
//!
//! Intent: typing feels instant on a slow link.
//! Constraints: a guess is shown only after the program has echoed a key on
//! this line, so a password typed at a prompt without echo never shows, and
//! neither does its length (the cursor stays put too).
//! Boundary conditions: a program that stops echoing in the middle of a line,
//! without moving the cursor, cannot be told apart until a guess expires. On a
//! link slower than `EXPIRE` nothing is guessed.

use std::time::{Duration, Instant};
use unicode_width::UnicodeWidthChar;

const EXPIRE: Duration = Duration::from_millis(1500);

#[derive(Clone, Debug)]
pub struct Pred {
    pub row: u16,
    pub col: u16,
    pub ch: char,
    at: Instant,
}

/// Intent: the keys typed ahead of the program, and whether they may be shown.
/// Constraints: `echoed_to` is where the last confirmed echo left the cursor;
/// `None` means the program has not shown that it echoes, and hides all guesses.
/// Boundary conditions: starts hidden, and again after every `clear`.
pub struct Predictor {
    pub enabled: bool,
    items: Vec<Pred>,
    echoed_to: Option<(u16, u16)>,
}

impl Pred {
    /// Intent: where the cursor goes once this key is echoed.
    /// Constraints: same row; wrapping is never guessed.
    /// Boundary conditions: a character of unknown width counts as one cell.
    fn end(&self) -> (u16, u16) {
        (self.row, self.col + self.ch.width().unwrap_or(1) as u16)
    }
}

impl Predictor {
    pub fn new(enabled: bool) -> Predictor {
        Predictor {
            enabled,
            items: Vec::new(),
            echoed_to: None,
        }
    }

    /// Intent: forget the guesses and the proof that the program echoes.
    /// Constraints: call it whenever another pane gets the keys.
    /// Boundary conditions: harmless when there is nothing to forget.
    pub fn clear(&mut self) {
        self.items.clear();
        self.echoed_to = None;
    }

    /// Intent: the guesses to draw.
    /// Constraints: none before the program has echoed a key on this line.
    /// Boundary conditions: empty while the program's echo is unproven.
    pub fn items(&self) -> &[Pred] {
        match self.echoed_to {
            Some(_) => &self.items,
            None => &[],
        }
    }

    /// Where the cursor should be drawn while predictions are pending.
    ///
    /// Intent: the cursor stands behind the last guess that is drawn.
    /// Constraints: follows `items()`, so hidden guesses do not move it.
    /// Boundary conditions: `None` without drawn guesses.
    pub fn cursor(&self) -> Option<(u16, u16)> {
        self.items().last().map(Pred::end)
    }

    /// Bytes the user sent to the program.
    ///
    /// Intent: guess what the program will echo, and where.
    /// Constraints: Enter, control keys and escape sequences may start a new
    /// prompt, so they end the proof that the program echoes.
    /// Boundary conditions: a cursor that is not where the last echo left it
    /// means the program printed something, and a guess older than `EXPIRE`
    /// that it did not answer; both hide the guesses again.
    pub fn typed(&mut self, bytes: &[u8], screen: &vt100::Screen) {
        if !self.enabled || screen.hide_cursor() {
            self.clear();
            return;
        }
        let Ok(text) = std::str::from_utf8(bytes) else {
            self.clear();
            return;
        };
        self.drop_unanswered();
        if self.items.is_empty() && self.echoed_to != Some(screen.cursor_position()) {
            self.echoed_to = None;
        }
        let cols = screen.size().1.get();
        let mut chars = text.chars().peekable();
        while let Some(ch) = chars.next() {
            if ch == '\x1b' {
                // Arrows, function keys, alt+key: whole sequences, never text.
                // They usually move the cursor, so old guesses are off too.
                self.clear();
                match chars.next() {
                    Some('[') => {
                        for c in chars.by_ref() {
                            if ('\x40'..='\x7e').contains(&c) {
                                break;
                            }
                        }
                    }
                    Some('O') => {
                        chars.next();
                    }
                    _ => {}
                }
                continue;
            }
            match ch {
                '\x7f' | '\x08' => {
                    self.items.pop();
                }
                c if c.is_control() => self.clear(),
                c => {
                    let w = c.width().unwrap_or(0) as u16;
                    if w == 0 {
                        continue;
                    }
                    let (row, col) = self.next_cell(screen);
                    if col + w > cols {
                        // Wrapping is the program's business; don't guess.
                        continue;
                    }
                    self.items.push(Pred {
                        row,
                        col,
                        ch: c,
                        at: Instant::now(),
                    });
                }
            }
        }
    }

    /// Intent: the cell the next key should land in.
    /// Constraints: counts hidden guesses too, they are on their way as well.
    /// Boundary conditions: the program's own cursor when nothing is pending.
    fn next_cell(&self, screen: &vt100::Screen) -> (u16, u16) {
        self.items
            .last()
            .map_or_else(|| screen.cursor_position(), Pred::end)
    }

    /// Intent: stop trusting a program that leaves a key without an echo.
    /// Constraints: later guesses build on the first one, so all go together.
    /// Boundary conditions: nothing pending changes nothing.
    fn drop_unanswered(&mut self) {
        if self.items.first().is_some_and(|p| p.at.elapsed() >= EXPIRE) {
            self.clear();
        }
    }

    /// The program's screen changed: confirm what it now shows, drop stale guesses.
    ///
    /// Intent: replace guesses with the program's own echo, and learn from it
    /// that the program echoes.
    /// Constraints: an echo is the same character with the cursor moved past
    /// it; text that was there before proves nothing.
    /// Boundary conditions: another character (`*`), a cursor elsewhere or an
    /// expired guess drops everything and hides new guesses until the next echo.
    pub fn reconcile(&mut self, screen: &vt100::Screen) {
        if self.items.is_empty() {
            return;
        }
        if screen.hide_cursor() {
            self.clear();
            return;
        }
        let (row, col) = screen.cursor_position();
        // The newest guess the screen already shows confirms it and everything before it.
        let shown = self.items.iter().rposition(|p| {
            (row == p.row && col > p.col)
                && screen
                    .cell(p.row, p.col)
                    .is_some_and(|c| c.contents().starts_with(p.ch))
        });
        if let Some(i) = shown {
            self.echoed_to = Some(self.items[i].end());
            self.items.drain(..=i);
        }
        self.drop_unanswered();
        if let Some(first) = self.items.first() {
            // Echo goes where the cursor is: a cursor elsewhere means our guess is off.
            if row != first.row || col > first.col {
                self.clear();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::nz;

    fn parser(rows: u16, cols: u16) -> vt100::Parser {
        vt100::Parser::new(nz(rows), nz(cols), 0)
    }

    #[test]
    fn guesses_follow_the_cursor_and_vanish_when_echoed() {
        let mut parser = parser(5, 20);
        parser.process(b"$ ");
        let mut p = Predictor::new(true);
        p.typed(b"ls", parser.screen());
        assert!(p.items().is_empty());
        assert_eq!(p.cursor(), None);
        parser.process(b"l");
        p.reconcile(parser.screen());
        assert_eq!(p.items().len(), 1);
        assert_eq!((p.items()[0].row, p.items()[0].col), (0, 3));
        assert_eq!(p.cursor(), Some((0, 4)));
        parser.process(b"s");
        p.reconcile(parser.screen());
        assert!(p.items().is_empty());
    }

    /// Intent: a predictor whose program has just echoed `x` after `prompt`.
    /// Constraints: goes through the public calls only.
    /// Boundary conditions: none, the prompt fits the screen.
    fn echoing(prompt: &[u8]) -> (vt100::Parser, Predictor) {
        let mut parser = parser(5, 40);
        parser.process(prompt);
        let mut p = Predictor::new(true);
        p.typed(b"x", parser.screen());
        parser.process(b"x");
        p.reconcile(parser.screen());
        (parser, p)
    }

    #[test]
    fn a_password_at_a_prompt_without_echo_never_shows() {
        let (mut parser, mut p) = echoing(b"$ ");
        p.typed(b"\r", parser.screen());
        parser.process(b"\r\nPassword: ");
        p.reconcile(parser.screen());
        for key in [b"s", b"3", b"c"] {
            p.typed(key, parser.screen());
            p.reconcile(parser.screen());
            assert!(p.items().is_empty());
            assert_eq!(p.cursor(), None, "a moving cursor would tell the length");
        }
    }

    #[test]
    fn a_prompt_that_prints_stars_shows_no_letters() {
        let mut parser = parser(5, 40);
        parser.process(b"Password: ");
        let mut p = Predictor::new(true);
        for key in [b"s", b"3", b"c"] {
            p.typed(key, parser.screen());
            assert!(p.items().is_empty());
            parser.process(b"*");
            p.reconcile(parser.screen());
            assert!(p.items().is_empty());
        }
    }

    #[test]
    fn a_password_prompt_that_appears_while_typing_stops_the_guesses() {
        // Typed ahead while `sudo` starts: the shell still echoes, then sudo asks.
        let (mut parser, mut p) = echoing(b"");
        parser.process(b"\r\n[sudo] password: ");
        p.reconcile(parser.screen());
        p.typed(b"s3cret", parser.screen());
        assert!(p.items().is_empty());
        assert_eq!(p.cursor(), None);
    }

    #[test]
    fn text_already_on_the_screen_is_no_echo() {
        // A suggestion shows `ls` behind the cursor, which has not moved.
        let mut parser = parser(5, 40);
        parser.process(b"$ ls\x1b[2D");
        let mut p = Predictor::new(true);
        p.typed(b"l", parser.screen());
        p.reconcile(parser.screen());
        p.typed(b"s", parser.screen());
        assert!(p.items().is_empty());
    }

    #[test]
    fn typing_goes_on_at_once_after_the_first_echo_and_over_spaces() {
        let (mut parser, mut p) = echoing(b"$ ");
        for key in "ls -la".chars() {
            let key = key.to_string();
            p.typed(key.as_bytes(), parser.screen());
            assert_eq!(p.items().len(), 1, "{key:?} shows before its echo");
            parser.process(key.as_bytes());
            p.reconcile(parser.screen());
            assert!(p.items().is_empty());
        }
    }

    #[test]
    fn an_unanswered_guess_ends_the_trust() {
        let (parser, mut p) = echoing(b"$ ");
        p.typed(b"a", parser.screen());
        assert_eq!(p.items().len(), 1);
        p.items[0].at = Instant::now().checked_sub(EXPIRE).unwrap();
        p.typed(b"b", parser.screen());
        assert!(p.items().is_empty());
    }

    #[test]
    fn a_new_pane_starts_without_trust() {
        let (parser, mut p) = echoing(b"$ ");
        p.clear();
        p.typed(b"a", parser.screen());
        assert!(p.items().is_empty());
    }

    #[test]
    fn control_keys_and_backspace() {
        let parser = parser(5, 20);
        let mut p = Predictor::new(true);
        p.typed(b"abc\x7f", parser.screen());
        assert_eq!(p.items.len(), 2);
        p.typed(b"\r", parser.screen());
        assert!(p.items.is_empty());
    }

    #[test]
    fn escape_sequences_are_not_text() {
        let parser = parser(5, 20);
        let mut p = Predictor::new(true);
        p.typed(b"\x1b[A", parser.screen());
        assert!(p.items.is_empty());
        p.typed(b"\x1bOB", parser.screen());
        assert!(p.items.is_empty());
        p.typed(b"ab\x1b[Dc", parser.screen());
        assert_eq!(p.items.len(), 1);
        assert_eq!(p.items[0].ch, 'c');
        p.typed(b"\x1b[1;5C", parser.screen());
        assert!(p.items.is_empty());
    }

    #[test]
    fn disabled_predicts_nothing() {
        let parser = parser(5, 20);
        let mut p = Predictor::new(false);
        p.typed(b"abc", parser.screen());
        assert!(p.items().is_empty());
    }
}
