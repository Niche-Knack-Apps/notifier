//! Log lines on standard error: a time, a level and a sentence. Under systemd they land in the journal.

use crate::util::{now, rfc3339};

pub fn info(message: &str) {
    eprintln!("{} INFO {message}", rfc3339(now()));
}

pub fn warn(message: &str) {
    eprintln!("{} WARN {message}", rfc3339(now()));
}
