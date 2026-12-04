//! `~/.omnix/`, overridable with `OMNIX_HOME` for tests and for a machine
//! with more than one profile.

use std::path::PathBuf;

use anyhow::{Context, Result};

pub fn home_dir() -> Result<PathBuf> {
    if let Ok(p) = std::env::var("OMNIX_HOME") {
        return Ok(PathBuf::from(p));
    }
    dirs::home_dir()
        .map(|h| h.join(".omnix"))
        .context("no home directory found; set OMNIX_HOME")
}
