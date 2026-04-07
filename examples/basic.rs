//! Minimal example of using `TermGrid` to assert on a synthesized PTY-output
//! byte stream. In a real test you'd get the bytes from a PTY library
//! (portable-pty, expectrl, raw forkpty, ...) — `TermGrid` doesn't care
//! where they come from.
//!
//! Run with: `cargo run --example basic`

use ratatui_e2e::TermGrid;

fn main() {
    // Pretend a TUI rendered this status bar at the bottom of an 80×24 terminal:
    //
    //   ESC [ 24 ; 1 H        — cursor to row 24, col 1 (1-indexed)
    //   ESC [ 1 ; 7 m         — bold + reverse video
    //   " claude-opus-4-6 "   — printable content
    //   ESC [ 0 m             — reset attributes
    //   " | ctx 5% | needles 12 "
    //   ESC [ K               — erase to end of line
    let raw = b"\x1b[24;1H\x1b[1;7m claude-opus-4-6 \x1b[0m | ctx 5% | needles 12 \x1b[K";

    let mut grid = TermGrid::new(80, 24);
    grid.feed(raw);

    println!("--- rendered grid ---");
    println!("{}", grid);
    println!("--- end grid ---");
    println!();
    println!("non-blank cells: {}", grid.non_blank_cells());
    println!("cursor at:       {:?}", grid.cursor());
    println!();

    // Behavioral assertions you'd write in a real test:
    assert!(grid.contains("claude-opus-4-6"));
    assert!(grid.contains("ctx 5%"));
    assert!(grid.contains("needles 12"));
    assert!(grid.row(23).contains("claude-opus-4-6"));
    assert_eq!(grid.find("claude-opus-4-6"), Some((23, 1)));

    println!("all assertions passed");
}
