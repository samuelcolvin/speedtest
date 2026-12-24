//! A block of lines redrawn in place, and the terminal settings it needs.

use std::fmt::Write as _;
use std::io::Write as _;

use crate::bar::{CLEAR_LINE, stdout_is_tty};

const CLEAR_BELOW: &str = "\x1b[J";
const WRAP_OFF: &str = "\x1b[?7l";
const WRAP_ON: &str = "\x1b[?7h";

/// Stops the terminal from echoing keys and from discarding pending output on Ctrl+C, either of
/// which would leave a `LiveBlock` half drawn. Restores the previous settings when dropped.
struct QuietTerminal {
    original: libc::termios,
}

impl QuietTerminal {
    /// Returns `None` if stdout is not a terminal or this is a background job, which the system
    /// would suspend for changing the settings.
    fn new() -> Option<Self> {
        // SAFETY: `termios` is plain data that `tcgetattr` fills in, and it is only used when
        // that call succeeds.
        unsafe {
            if libc::tcgetpgrp(libc::STDOUT_FILENO) != libc::getpgrp() {
                return None;
            }
            let mut original: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(libc::STDOUT_FILENO, &raw mut original) != 0 {
                return None;
            }
            let mut quiet = original;
            quiet.c_lflag &= !libc::ECHO;
            quiet.c_lflag |= libc::NOFLSH;
            libc::tcsetattr(libc::STDOUT_FILENO, libc::TCSANOW, &raw const quiet);
            Some(Self { original })
        }
    }
}

impl Drop for QuietTerminal {
    fn drop(&mut self) {
        // SAFETY: `original` was filled in by `tcgetattr`.
        unsafe {
            libc::tcsetattr(libc::STDOUT_FILENO, libc::TCSANOW, &raw const self.original);
        }
    }
}

/// Several lines redrawn in place, for a table that refines as results arrive.
pub struct LiveBlock {
    tty: bool,
    /// Number of lines drawn above the cursor.
    drawn: usize,
    _quiet: Option<QuietTerminal>,
}

impl LiveBlock {
    pub fn new() -> Self {
        Self {
            tty: stdout_is_tty(),
            drawn: 0,
            _quiet: QuietTerminal::new(),
        }
    }

    pub fn is_tty(&self) -> bool {
        self.tty
    }

    /// Replace the block. No-op when stdout is not a terminal.
    pub fn update(&mut self, lines: &[String]) {
        if self.tty {
            // Without wrapping, each line takes one row, so moving up by the line count
            // reaches the top of the block even when the terminal is narrower than the text.
            Self::draw(&format!("{WRAP_OFF}{}{WRAP_ON}", self.frame(lines)));
            self.drawn = lines.len();
        }
    }

    /// Replace the block for the last time, wrapping long lines so that no text is cut off.
    pub fn finish(&mut self, lines: &[String]) {
        if self.tty {
            // Wrapped lines take several rows, so clear the old block before drawing over it.
            let up = self.move_to_top();
            Self::draw(&format!("{up}{CLEAR_BELOW}{}\n", lines.join("\n")));
        } else {
            Self::draw(&(lines.join("\n") + "\n"));
        }
        self.drawn = 0;
    }

    fn move_to_top(&self) -> String {
        // Moving up by zero would still move up one line.
        match self.drawn {
            0 => String::new(),
            n => format!("\r\x1b[{n}A"),
        }
    }

    fn frame(&self, lines: &[String]) -> String {
        let mut frame = self.move_to_top();
        for line in lines {
            let _ = writeln!(frame, "{CLEAR_LINE}{line}");
        }
        frame.push_str(CLEAR_BELOW);
        frame
    }

    fn draw(text: &str) {
        let mut out = std::io::stdout().lock();
        let _ = out.write_all(text.as_bytes());
        let _ = out.flush();
    }
}
