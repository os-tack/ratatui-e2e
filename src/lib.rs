//! # ratatui-e2e
//!
//! Terminal cell-grid reconstruction for end-to-end testing of [ratatui]
//! TUIs (and any other terminal application).
//!
//! ## Why this exists
//!
//! End-to-end testing a TUI usually means:
//!
//! 1. Spawn the binary in a pseudo-terminal (PTY)
//! 2. Send keystrokes
//! 3. Read raw VT100/ANSI bytes back from the PTY
//! 4. Assert that the right thing rendered
//!
//! Steps 1–3 are well-served by existing crates ([`portable-pty`], [`expectrl`],
//! raw [`nix::pty::forkpty`], etc.). **Step 4 is where most test suites
//! collapse into liveness smoke tests** — `assert!(raw.contains("foo"))` or
//! `assert!(raw.len() > 100)` — because reconstructing what the terminal
//! actually rendered from a stream of escape sequences is annoying.
//!
//! `TermGrid` does that reconstruction. It drives a [`vte::Parser`] over
//! raw PTY bytes and tracks an N×M grid of characters plus cursor position,
//! handling the CSI sequences ratatui actually emits: cursor positioning
//! (CUP/HVP/CUU/CUD/CUF/CUB/CHA/VPA), erase (ED/EL), save/restore cursor,
//! and basic control characters (LF/CR/BS). SGR (color/style) is parsed
//! and discarded — behavioral assertions care about content, not attributes.
//!
//! With a populated grid you can write *real* behavioral assertions:
//!
//! ```rust
//! use ratatui_e2e::TermGrid;
//!
//! // After collecting raw PTY output...
//! let raw = b"\x1b[24;1H\x1b[1;7m claude-opus-4-6 \x1b[0m | ctx 5%\x1b[K";
//!
//! let mut grid = TermGrid::new(80, 24);
//! grid.feed(raw);
//!
//! assert!(grid.contains("claude-opus-4-6"));
//! assert!(grid.row(23).contains("ctx 5%"));
//! assert_eq!(grid.find("claude-opus-4-6"), Some((23, 1)));
//! ```
//!
//! ## What this is NOT
//!
//! - **Not a PTY library.** Bring your own. `ratatui-e2e` only takes raw bytes.
//! - **Not a full terminal emulator.** It does enough VT100 to test ratatui
//!   TUIs (and most other "well-behaved" terminal apps that position output
//!   explicitly via CUP). It does *not* implement scrolling, alternate
//!   screen buffers, wide-character (CJK) double-width handling, mouse
//!   tracking, or sixel graphics. If your TUI relies on any of those, this
//!   crate is not enough.
//! - **Not a snapshot testing framework.** No file-based golden snapshots.
//!   Use `insta` or `expect-test` on top of [`TermGrid::text()`] if you
//!   want that.
//!
//! ## Lessons learned during the original use case
//!
//! `TermGrid` was extracted from [ostk]'s test suite after we built it to
//! solve our own dogfooding problem. While tightening the existing tests
//! we surfaced four classes of bug that any PTY-based TUI test suite is
//! likely to hit. They're worth knowing about:
//!
//! ### 1. Permissive escape hatches in assertions
//!
//! Tests written before grid reconstruction tend to look like:
//!
//! ```ignore
//! assert!(text.contains("opus") || raw.len() > 200, "...");
//! ```
//!
//! That `|| raw.len() > 200` is a smoke test pretending to be a behavioral
//! test. It passes when the TUI emits *any* bytes, including a launch
//! splash that contains zero of the expected content. **Strict assertions
//! catch the regressions you actually care about.** Drop the escape hatches.
//!
//! ### 2. Multi-stage boot consuming keystrokes
//!
//! Many TUIs render a boot screen (POST checks, splash, ready overlay)
//! before transitioning to the interactive input loop. Tests that send
//! keystrokes before the boot screen has dismissed have those keystrokes
//! consumed by the boot screen state machine instead of the post-boot
//! input handler. The fix is to drain until a marker only present in the
//! post-boot UI appears (e.g. a status bar element) before sending any
//! interactive input. Don't synchronize on byte count; synchronize on
//! semantic markers.
//!
//! ### 3. Crossterm escape-sequence parsing race
//!
//! If your test sends keystrokes byte-by-byte (with inter-byte delays for
//! the TUI to process each one), multi-byte escape sequences like `\x1b?`
//! (Alt+?) will be split across the delay window. Crossterm has a short
//! escape-sequence reassembly timeout; exceeding it causes the sequence
//! to be delivered as two separate key events (`Esc` then `?`) instead
//! of one Alt+? event. **Write multi-byte escape sequences as a single
//! `write_stdin()` call**, not via your byte-at-a-time helper.
//!
//! ### 4. Env-var races in parallel test binaries
//!
//! If your spawn helper mutates global env vars (e.g. unsetting
//! `ANTHROPIC_API_KEY` so the TUI doesn't make real API calls), wrap the
//! mutation in a `static ENV_LOCK: Mutex<()>`. Cargo runs tests in
//! parallel within a single test binary; without serialization the env
//! state is non-deterministic at fork time and tests pass in isolation
//! but flake under load.
//!
//! [ratatui]: https://crates.io/crates/ratatui
//! [`portable-pty`]: https://crates.io/crates/portable-pty
//! [`expectrl`]: https://crates.io/crates/expectrl
//! [`nix::pty::forkpty`]: https://docs.rs/nix/latest/nix/pty/fn.forkpty.html
//! [ostk]: https://github.com/os-tack/ostk

use std::fmt;

use vte::{Params, Perform};

/// A reconstructed terminal cell grid built by parsing VT100/ANSI bytes.
///
/// Drives a [`vte::Parser`] over raw PTY output and tracks an N×M grid
/// of characters plus cursor position. Handles cursor positioning,
/// erase, save/restore cursor, and basic control characters. SGR
/// (color/style) is parsed and discarded.
///
/// See the [crate-level docs](crate) for the rationale, the API contract,
/// and the lessons-learned section.
///
/// # Example
///
/// ```rust
/// use ratatui_e2e::TermGrid;
///
/// let mut grid = TermGrid::new(40, 10);
/// grid.feed(b"\x1b[3;5HHello, world!");
///
/// assert_eq!(grid.row(2), "    Hello, world!");
/// assert!(grid.contains("Hello"));
/// assert_eq!(grid.find("Hello"), Some((2, 4)));
/// ```
pub struct TermGrid {
    width: usize,
    height: usize,
    cells: Vec<Vec<char>>, // [row][col]
    cur_row: usize,
    cur_col: usize,
    saved_cursor: Option<(usize, usize)>,
}

impl TermGrid {
    /// Create a new blank grid with the given dimensions.
    ///
    /// `width` and `height` should match the PTY size you set with your
    /// PTY library's `resize()` call. The TUI you're testing reads
    /// `COLUMNS`/`LINES` (or the equivalent terminal interrogation) from
    /// the same PTY, so its layout assumptions match the grid you parse.
    ///
    /// Cells are initialized to ASCII space (`' '`).
    pub fn new(width: usize, height: usize) -> Self {
        Self {
            width,
            height,
            cells: vec![vec![' '; width]; height],
            cur_row: 0,
            cur_col: 0,
            saved_cursor: None,
        }
    }

    /// The grid width in columns.
    pub fn width(&self) -> usize {
        self.width
    }

    /// The grid height in rows.
    pub fn height(&self) -> usize {
        self.height
    }

    /// Current cursor position as `(row, col)`, both 0-indexed.
    pub fn cursor(&self) -> (usize, usize) {
        (self.cur_row, self.cur_col)
    }

    /// Drive the [`vte::Parser`] over the given raw PTY bytes, updating
    /// the grid in place.
    ///
    /// You can call `feed` multiple times to incrementally parse a stream
    /// — each call creates a fresh `vte::Parser`, so partial multi-byte
    /// escape sequences split across calls will not parse correctly.
    /// In practice, accumulate bytes from your PTY into a `Vec<u8>` and
    /// call `feed` once after the drain completes.
    pub fn feed(&mut self, bytes: &[u8]) {
        let mut parser = vte::Parser::new();
        parser.advance(self, bytes);
    }

    /// Get a row as a `String`, trimmed of trailing whitespace.
    ///
    /// Returns the empty string if `r` is out of bounds.
    pub fn row(&self, r: usize) -> String {
        self.cells
            .get(r)
            .map(|row| row.iter().collect::<String>().trim_end().to_string())
            .unwrap_or_default()
    }

    /// Get a single cell. Returns `None` if the coordinates are out of bounds.
    pub fn cell(&self, r: usize, c: usize) -> Option<char> {
        self.cells.get(r).and_then(|row| row.get(c).copied())
    }

    /// Render the entire grid as a multi-line string with rows joined by `\n`.
    /// Trailing whitespace on each row is trimmed.
    pub fn text(&self) -> String {
        (0..self.height)
            .map(|r| self.row(r))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Find a substring anywhere on the grid. Returns `(row, col)` of the
    /// first match, or `None`.
    ///
    /// `col` is the character position within the row (not a byte offset),
    /// so it's accurate for ASCII content. For non-ASCII rows it
    /// approximates display column — wide characters (CJK, emoji) are
    /// counted as one column.
    pub fn find(&self, needle: &str) -> Option<(usize, usize)> {
        for (r, row) in self.cells.iter().enumerate() {
            let row_str: String = row.iter().collect();
            if let Some(byte_idx) = row_str.find(needle) {
                let col = row_str[..byte_idx].chars().count();
                return Some((r, col));
            }
        }
        None
    }

    /// True if any row contains the substring.
    pub fn contains(&self, needle: &str) -> bool {
        self.find(needle).is_some()
    }

    /// True if the specific row contains the substring.
    pub fn row_contains(&self, r: usize, needle: &str) -> bool {
        self.row(r).contains(needle)
    }

    /// Number of cells whose value is not ASCII space (`' '`). Useful as
    /// a rough "did the TUI render anything?" precondition.
    pub fn non_blank_cells(&self) -> usize {
        self.cells
            .iter()
            .flat_map(|row| row.iter())
            .filter(|&&c| c != ' ')
            .count()
    }

    fn put_char(&mut self, c: char) {
        if self.cur_row < self.height && self.cur_col < self.width {
            self.cells[self.cur_row][self.cur_col] = c;
        }
        if self.cur_col + 1 < self.width {
            self.cur_col += 1;
        }
        // Don't auto-wrap; ratatui positions every character explicitly via CUP.
        // For terminal apps that rely on auto-wrap, you'll need a different
        // strategy.
    }
}

impl fmt::Display for TermGrid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text())
    }
}

impl Perform for TermGrid {
    fn print(&mut self, c: char) {
        self.put_char(c);
    }

    fn execute(&mut self, byte: u8) {
        match byte {
            b'\n' => {
                if self.cur_row + 1 < self.height {
                    self.cur_row += 1;
                }
            }
            b'\r' => {
                self.cur_col = 0;
            }
            0x08 => {
                if self.cur_col > 0 {
                    self.cur_col -= 1;
                }
            }
            _ => {}
        }
    }

    fn csi_dispatch(
        &mut self,
        params: &Params,
        _intermediates: &[u8],
        _ignore: bool,
        action: char,
    ) {
        let p: Vec<u16> = params.iter().flat_map(|p| p.iter().copied()).collect();
        let p1 = p.first().copied().unwrap_or(0);
        let p2 = p.get(1).copied().unwrap_or(0);

        match action {
            // CUP / HVP — Cursor Position (1-indexed → 0-indexed)
            'H' | 'f' => {
                let row = if p1 == 0 { 1 } else { p1 } as usize - 1;
                let col = if p2 == 0 { 1 } else { p2 } as usize - 1;
                self.cur_row = row.min(self.height.saturating_sub(1));
                self.cur_col = col.min(self.width.saturating_sub(1));
            }
            // CUU — Cursor Up
            'A' => {
                let n = if p1 == 0 { 1 } else { p1 } as usize;
                self.cur_row = self.cur_row.saturating_sub(n);
            }
            // CUD — Cursor Down
            'B' => {
                let n = if p1 == 0 { 1 } else { p1 } as usize;
                self.cur_row = (self.cur_row + n).min(self.height.saturating_sub(1));
            }
            // CUF — Cursor Forward
            'C' => {
                let n = if p1 == 0 { 1 } else { p1 } as usize;
                self.cur_col = (self.cur_col + n).min(self.width.saturating_sub(1));
            }
            // CUB — Cursor Back
            'D' => {
                let n = if p1 == 0 { 1 } else { p1 } as usize;
                self.cur_col = self.cur_col.saturating_sub(n);
            }
            // CHA — Cursor Horizontal Absolute (1-indexed)
            'G' => {
                let col = if p1 == 0 { 1 } else { p1 } as usize - 1;
                self.cur_col = col.min(self.width.saturating_sub(1));
            }
            // VPA — Vertical Position Absolute (1-indexed)
            'd' => {
                let row = if p1 == 0 { 1 } else { p1 } as usize - 1;
                self.cur_row = row.min(self.height.saturating_sub(1));
            }
            // ED — Erase in Display
            'J' => match p1 {
                0 => {
                    if self.cur_row < self.height {
                        for c in self.cur_col..self.width {
                            self.cells[self.cur_row][c] = ' ';
                        }
                    }
                    for r in (self.cur_row + 1)..self.height {
                        for c in 0..self.width {
                            self.cells[r][c] = ' ';
                        }
                    }
                }
                1 => {
                    for r in 0..self.cur_row.min(self.height) {
                        for c in 0..self.width {
                            self.cells[r][c] = ' ';
                        }
                    }
                    if self.cur_row < self.height {
                        for c in 0..=self.cur_col.min(self.width - 1) {
                            self.cells[self.cur_row][c] = ' ';
                        }
                    }
                }
                2 | 3 => {
                    for row in self.cells.iter_mut() {
                        for c in row.iter_mut() {
                            *c = ' ';
                        }
                    }
                }
                _ => {}
            },
            // EL — Erase in Line
            'K' => {
                if self.cur_row < self.height {
                    match p1 {
                        0 => {
                            for c in self.cur_col..self.width {
                                self.cells[self.cur_row][c] = ' ';
                            }
                        }
                        1 => {
                            for c in 0..=self.cur_col.min(self.width - 1) {
                                self.cells[self.cur_row][c] = ' ';
                            }
                        }
                        2 => {
                            for c in 0..self.width {
                                self.cells[self.cur_row][c] = ' ';
                            }
                        }
                        _ => {}
                    }
                }
            }
            // CSI s / u — save / restore cursor
            's' => {
                self.saved_cursor = Some((self.cur_row, self.cur_col));
            }
            'u' => {
                if let Some((r, c)) = self.saved_cursor {
                    self.cur_row = r;
                    self.cur_col = c;
                }
            }
            // SGR (color/style) and everything else — ignore
            _ => {}
        }
    }

    fn hook(&mut self, _params: &Params, _intermediates: &[u8], _ignore: bool, _action: char) {}
    fn put(&mut self, _byte: u8) {}
    fn unhook(&mut self) {}
    fn osc_dispatch(&mut self, _params: &[&[u8]], _bell_terminated: bool) {}
    fn esc_dispatch(&mut self, _intermediates: &[u8], _ignore: bool, byte: u8) {
        // ESC 7 = save cursor (DECSC), ESC 8 = restore (DECRC)
        match byte {
            b'7' => self.saved_cursor = Some((self.cur_row, self.cur_col)),
            b'8' => {
                if let Some((r, c)) = self.saved_cursor {
                    self.cur_row = r;
                    self.cur_col = c;
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn print_at_origin() {
        let mut g = TermGrid::new(20, 5);
        g.feed(b"hello");
        assert_eq!(g.row(0), "hello");
        assert_eq!(g.cursor(), (0, 5));
    }

    #[test]
    fn cup_positions_cursor() {
        let mut g = TermGrid::new(20, 5);
        g.feed(b"\x1b[3;5Hworld");
        assert_eq!(g.row(2), "    world");
        assert!(g.contains("world"));
        assert_eq!(g.find("world"), Some((2, 4)));
    }

    #[test]
    fn cr_resets_column() {
        let mut g = TermGrid::new(20, 5);
        g.feed(b"first\rsecond");
        assert_eq!(g.row(0), "second");
    }

    #[test]
    fn lf_advances_row_keeps_column() {
        let mut g = TermGrid::new(20, 5);
        g.feed(b"abc\ndef");
        assert_eq!(g.row(0), "abc");
        assert_eq!(g.row(1), "   def");
    }

    #[test]
    fn crlf_advances_row_and_resets_column() {
        let mut g = TermGrid::new(20, 5);
        g.feed(b"abc\r\ndef");
        assert_eq!(g.row(0), "abc");
        assert_eq!(g.row(1), "def");
    }

    #[test]
    fn el_erase_to_end_of_line() {
        let mut g = TermGrid::new(20, 5);
        g.feed(b"hello world");
        g.feed(b"\x1b[1;6H\x1b[K");
        assert_eq!(g.row(0), "hello");
    }

    #[test]
    fn ed_erase_entire_screen() {
        let mut g = TermGrid::new(20, 5);
        g.feed(b"line1\r\nline2\r\nline3");
        g.feed(b"\x1b[2J");
        assert_eq!(g.non_blank_cells(), 0);
        assert_eq!(g.row(0), "");
        assert_eq!(g.row(1), "");
    }

    #[test]
    fn sgr_does_not_affect_content() {
        let mut g = TermGrid::new(20, 5);
        g.feed(b"\x1b[1;31mERROR\x1b[0m");
        assert_eq!(g.row(0), "ERROR");
    }

    #[test]
    fn relative_cursor_movement() {
        let mut g = TermGrid::new(20, 5);
        g.feed(b"abc");
        g.feed(b"\x1b[5C");
        g.feed(b"X");
        assert_eq!(g.row(0).len(), 9);
        assert_eq!(g.find("X"), Some((0, 8)));

        g.feed(b"\x1b[8D");
        g.feed(b"Y");
        assert_eq!(g.find("Y"), Some((0, 1)));
    }

    #[test]
    fn cha_horizontal_absolute() {
        let mut g = TermGrid::new(20, 5);
        g.feed(b"some text");
        g.feed(b"\x1b[1G");
        g.feed(b"X");
        assert_eq!(g.row(0), "Xome text");
    }

    #[test]
    fn save_restore_cursor_csi() {
        let mut g = TermGrid::new(20, 5);
        g.feed(b"abc");
        g.feed(b"\x1b[s");
        g.feed(b"\x1b[3;1Hxyz");
        g.feed(b"\x1b[u");
        g.feed(b"!");
        assert_eq!(g.row(0), "abc!");
        assert_eq!(g.row(2), "xyz");
    }

    #[test]
    fn status_bar_pattern() {
        // Simulate what a ratatui status bar produces:
        // CUP to last row, SGR styling, content, EL to end.
        let mut g = TermGrid::new(80, 24);
        g.feed(b"\x1b[24;1H");
        g.feed(b"\x1b[1;7m");
        g.feed(b" claude-opus-4-6 ");
        g.feed(b"\x1b[0m");
        g.feed(b" | ctx 5% | needles 12 ");
        g.feed(b"\x1b[K");

        assert!(g.contains("claude-opus-4-6"));
        assert!(g.contains("ctx 5%"));
        assert!(g.contains("needles 12"));
        assert!(g.row(23).contains("claude-opus-4-6"));
        assert_eq!(g.find("claude-opus-4-6"), Some((23, 1)));
    }

    #[test]
    fn cell_accessor_returns_none_out_of_bounds() {
        let g = TermGrid::new(5, 3);
        assert_eq!(g.cell(0, 0), Some(' '));
        assert_eq!(g.cell(2, 4), Some(' '));
        assert_eq!(g.cell(3, 0), None);
        assert_eq!(g.cell(0, 5), None);
    }

    #[test]
    fn display_impl_renders_grid() {
        let mut g = TermGrid::new(10, 3);
        g.feed(b"row0\r\nrow1\r\nrow2");
        assert_eq!(format!("{}", g), "row0\nrow1\nrow2");
    }
}
