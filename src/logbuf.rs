//! Keeps the most recent log lines in memory, so the control panel can show
//! them without anyone having to find the journal.

use std::collections::VecDeque;
use std::io::{self, Write};
use std::sync::{Mutex, OnceLock};

const KEEP: usize = 400;

static RECENT: OnceLock<Mutex<VecDeque<String>>> = OnceLock::new();

fn buffer() -> &'static Mutex<VecDeque<String>> {
    RECENT.get_or_init(|| Mutex::new(VecDeque::with_capacity(KEEP)))
}

/// The newest log lines, oldest first.
pub fn recent() -> Vec<String> {
    buffer().lock().unwrap_or_else(|e| e.into_inner()).iter().cloned().collect()
}

fn remember(text: &str) {
    let mut lines = buffer().lock().unwrap_or_else(|e| e.into_inner());
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        if lines.len() == KEEP {
            lines.pop_front();
        }
        lines.push_back(line.to_string());
    }
}

/// Writes to stderr, as usual, and remembers what it wrote.
pub struct Tee;

impl Write for Tee {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        remember(&String::from_utf8_lossy(buf));
        // Logging must never take the program down, whatever stderr is.
        let _ = io::stderr().write_all(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        let _ = io::stderr().flush();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_the_newest_lines() {
        let mut tee = Tee;
        for n in 0..KEEP + 20 {
            // Other tests log too; mark ours.
            remember(&format!("logbuf-test {n}\n"));
        }
        tee.flush().unwrap();
        let lines = recent();
        assert!(lines.len() <= KEEP);
        assert!(lines.iter().any(|l| l == &format!("logbuf-test {}", KEEP + 19)));
        assert!(!lines.iter().any(|l| l == "logbuf-test 0"), "the oldest lines make room");
    }
}
