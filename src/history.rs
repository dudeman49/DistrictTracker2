//! Keeps past visits between runs, as one line of JSON per visit.

use std::path::Path;
use std::{fs, io};

use chrono::{DateTime, Local, TimeDelta};

use crate::config::KeepHistory;
use crate::tracker::Visit;

impl KeepHistory {
    /// Visits from before this are dropped.
    pub fn oldest(self, now: DateTime<Local>) -> Option<DateTime<Local>> {
        let days = match self {
            Self::Session | Self::Forever => return None,
            Self::Month => 30,
            Self::Year => 365,
        };
        Some(now - TimeDelta::days(days))
    }
}

/// Reads the saved visits, oldest first. A line that can't be read, like one
/// from a newer version, is skipped rather than losing the rest.
pub fn load(path: &Path) -> Result<Vec<Visit>, String> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(text
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(format!("Can't read the saved history: {e}")),
    }
}

pub fn save(path: &Path, visits: &[Visit]) -> Result<(), String> {
    let write = || {
        let mut text = String::new();
        for visit in visits {
            text += &serde_json::to_string(visit)?;
            text.push('\n');
        }
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        // Replaced in one step, so a crash can't leave half a file.
        let new = path.with_extension("new");
        fs::write(&new, text)?;
        fs::rename(&new, path)
    };
    write().map_err(|e: io::Error| format!("Can't save the history: {e}"))
}

/// Deletes the saved history, if there is one.
pub fn delete(path: &Path) -> Result<(), String> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => {
            Err(format!("Can't delete the saved history: {e}"))
        }
        _ => Ok(()),
    }
}
