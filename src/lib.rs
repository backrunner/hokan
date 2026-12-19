#![forbid(unsafe_code)]

pub mod ai;
pub mod app;
pub mod cli;
pub mod completion;
pub mod config;
pub mod diagnostics;
pub mod history;
pub mod parser;
pub mod platform;
pub mod project;
pub mod providers;
pub mod pty;
pub mod safety;
pub mod shell;
pub mod specs;
pub mod terminal;
pub mod update;

#[must_use]
pub fn history_now_ms() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| {
            duration.as_millis().min(i64::MAX as u128) as i64
        })
}

#[must_use]
pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;

    use sha2::{Digest, Sha256};

    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

mod error;
mod local_file;

pub use error::{Error, Result};
