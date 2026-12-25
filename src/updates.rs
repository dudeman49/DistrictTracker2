//! Tells whether there is a newer version. It only looks: downloading is up to
//! the user.

use std::fmt;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use serde::Deserialize;

use crate::web;

const LATEST_API: &str = "https://api.github.com/repos/dudeman49/DistrictTracker2/releases/latest";
/// Where people download it.
pub const DOWNLOAD_PAGE: &str = "https://github.com/dudeman49/DistrictTracker2/releases/latest";

const INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);
const RETRY: Duration = Duration::from_secs(60 * 60);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version(u32, u32, u32);

impl Version {
    pub fn current() -> Self {
        Self::parse(env!("CARGO_PKG_VERSION")).unwrap_or(Self(0, 0, 0))
    }

    /// Reads `1.2.3` or `v1.2.3`.
    fn parse(text: &str) -> Option<Self> {
        let mut parts = text.strip_prefix('v').unwrap_or(text).split('.');
        let mut next = || parts.next()?.parse().ok();
        let version = Self(next()?, next()?, next()?);
        parts.next().is_none().then_some(version)
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.0, self.1, self.2)
    }
}

fn parse_release(json: &str) -> Option<Version> {
    #[derive(Deserialize)]
    struct Release {
        tag_name: String,
    }
    let release: Release = serde_json::from_str(json).ok()?;
    Version::parse(&release.tag_name)
}

pub struct Updates {
    newer: Arc<Mutex<Option<Version>>>,
    tx: Sender<bool>,
}

impl Updates {
    /// Looks now and once a day, on its own thread. `on_found` runs when there
    /// is a newer version.
    pub fn start(mut enabled: bool, on_found: impl Fn() + Send + 'static) -> Self {
        let (tx, rx) = mpsc::channel();
        let newer = Arc::new(Mutex::new(None));
        let found = newer.clone();
        thread::spawn(move || {
            loop {
                if !enabled {
                    match rx.recv() {
                        Ok(now) => enabled = now,
                        Err(_) => return,
                    }
                    continue;
                }
                // Not worth bothering anyone if it fails; it's tried again.
                let latest = web::get(LATEST_API).ok().and_then(|r| parse_release(&r));
                if latest.is_some_and(|v| v > Version::current()) {
                    *found.lock().unwrap_or_else(|e| e.into_inner()) = latest;
                    on_found();
                }
                let wait = if latest.is_some() { INTERVAL } else { RETRY };
                // Saving other settings must not start another look.
                loop {
                    match rx.recv_timeout(wait) {
                        Ok(true) => {}
                        Ok(false) => {
                            enabled = false;
                            break;
                        }
                        Err(RecvTimeoutError::Timeout) => break,
                        Err(RecvTimeoutError::Disconnected) => return,
                    }
                }
            }
        });
        Self { newer, tx }
    }

    pub fn set_enabled(&self, enabled: bool) {
        let _ = self.tx.send(enabled);
    }

    /// The newest version, if this isn't it.
    pub fn newer(&self) -> Option<Version> {
        *self.newer.lock().unwrap_or_else(|e| e.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_versions() {
        let version = |text| Version::parse(text).unwrap();
        assert!(version("v1.0.1") > version("1.0.0"));
        assert!(version("1.10.0") > version("1.9.9"));
        assert!(version("v2.0.0") > version("v1.99.99"));
        assert_eq!(version("v1.0.0"), version("1.0.0"));
        assert_eq!(version("v1.2.3").to_string(), "1.2.3");
        assert!(Version::current() >= version("1.0.0"));
        for text in ["", "v1", "1.0", "1.0.0.0", "1.0.0-beta", "latest"] {
            assert_eq!(Version::parse(text), None, "{text}");
        }
    }

    #[test]
    fn reads_the_latest_release() {
        let json = r#"{"tag_name": "v1.4.0", "name": "Anything", "assets": []}"#;
        assert_eq!(parse_release(json), Version::parse("1.4.0"));
        assert_eq!(parse_release(r#"{"message": "Not Found"}"#), None);
        assert_eq!(parse_release("<html>"), None);
    }
}
