//! Scrubs each stdin line at the strict level and prints the result.
//! Used by `scripts/security/canary.sh` to confirm every canary is one the
//! scrubber is meant to catch before it goes on screen. Not shipped.

use std::io::{self, BufRead, Write};

use aftersight_scrub::{scrub, ScrubLevel};

fn main() -> io::Result<()> {
    let stdin = io::stdin();
    let mut out = io::stdout().lock();
    for line in stdin.lock().lines() {
        writeln!(out, "{}", scrub(&line?, ScrubLevel::Strict).text)?;
    }
    Ok(())
}
