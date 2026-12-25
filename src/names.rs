//! TLOPO district names, kept current from the game's public API.
//!
//! The last known list is saved to disk so names also work offline.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::time::Duration;
use std::{fs, io};

use serde::Deserialize;
use ureq::tls::{RootCerts, TlsConfig, TlsProvider};

use crate::games::district_id;

pub const TLOPO_API: &str = "https://api.tlopo.com/shards/";
const TIMEOUT: Duration = Duration::from_secs(10);
const MAX_RESPONSE: u64 = 1024 * 1024;

/// District id to name.
pub type Names = BTreeMap<u32, String>;

/// Downloads the current list. Blocks, so call it off the tracking thread.
pub fn fetch() -> Result<Names, String> {
    let tls = TlsConfig::builder()
        .provider(TlsProvider::NativeTls)
        .root_certs(RootCerts::PlatformVerifier)
        .build();
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .tls_config(tls)
        .https_only(true)
        .timeout_global(Some(TIMEOUT))
        .user_agent("district-tracker")
        .build()
        .into();
    let body = agent
        .get(TLOPO_API)
        .call()
        .and_then(|mut r| {
            r.body_mut()
                .with_config()
                .limit(MAX_RESPONSE)
                .read_to_string()
        })
        .map_err(|e| e.to_string())?;
    parse(&body)
}

fn parse(json: &str) -> Result<Names, String> {
    #[derive(Deserialize)]
    struct Shard {
        name: String,
    }
    let shards: HashMap<String, Shard> =
        serde_json::from_str(json).map_err(|e| format!("unexpected response: {e}"))?;
    let names: Names = shards
        .into_iter()
        .filter_map(|(shard, info)| {
            let name: String = info.name.chars().filter(|c| !c.is_control()).collect();
            let name = name.trim();
            (!name.is_empty()).then_some((district_id(shard.as_bytes())?, name.to_string()))
        })
        .collect();
    if names.is_empty() {
        return Err("the response had no districts".into());
    }
    Ok(names)
}

/// A missing or damaged cache is just an empty list; the API refills it.
pub fn load_cache(path: &Path) -> Names {
    fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

pub fn save_cache(path: &Path, names: &Names) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    fs::write(path, serde_json::to_vec_pretty(names)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_api_response() {
        let json = r#"{
            "404000000": {"available": true, "name": "Cortos", "population": 12,
                          "fleet": {"type": "qar"}},
            "413000000": {"available": false, "name": " Tortos\n", "population": 0},
            "bogus": {"name": "Ignored"}
        }"#;
        let expected = Names::from([(4040, "Cortos".into()), (4130, "Tortos".into())]);
        assert_eq!(parse(json), Ok(expected));
    }

    #[test]
    fn rejects_unusable_responses() {
        for json in ["", "<html>", "{}", r#"{"404000000": {}}"#] {
            assert!(parse(json).is_err(), "{json}");
        }
    }

    #[test]
    fn cache_round_trip() {
        let path = std::env::temp_dir().join(format!("dt-names-{}.json", std::process::id()));
        assert!(load_cache(&path).is_empty());
        let names = Names::from([(4040, "Cortos".into())]);
        save_cache(&path, &names).unwrap();
        assert_eq!(load_cache(&path), names);
        fs::write(&path, "garbage").unwrap();
        assert!(load_cache(&path).is_empty());
        fs::remove_file(&path).unwrap();
    }
}
