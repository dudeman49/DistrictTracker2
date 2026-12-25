//! Small downloads over HTTPS.

use std::time::Duration;

use ureq::tls::{RootCerts, TlsConfig, TlsProvider};

const TIMEOUT: Duration = Duration::from_secs(10);
const MAX_RESPONSE: u64 = 1024 * 1024;

/// Blocks, so call it off the threads that track and draw.
pub fn get(url: &str) -> Result<String, String> {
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
    agent
        .get(url)
        .call()
        .and_then(|mut r| {
            r.body_mut()
                .with_config()
                .limit(MAX_RESPONSE)
                .read_to_string()
        })
        .map_err(|e| e.to_string())
}
