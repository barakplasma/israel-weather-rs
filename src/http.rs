//! The one place HTTP clients for IMS are configured: who we are, how long we wait, and a
//! shared connection pool, instead of each caller building its own client per request.

use std::sync::OnceLock;
use std::time::Duration;

use reqwest::blocking::{Client, ClientBuilder};

use crate::Error;

/// Sent on every request this crate makes to IMS, so they can see who we are.
pub(crate) const USER_AGENT: &str = concat!(
    "israel-weather-rs/",
    env!("CARGO_PKG_VERSION"),
    " (+https://github.com/barakplasma/israel-weather-rs)"
);

/// The common configuration. Callers add what differs (timeouts, redirects).
pub(crate) fn builder() -> ClientBuilder {
    Client::builder()
        .user_agent(USER_AGENT)
        .connect_timeout(Duration::from_secs(30))
        .timeout(Duration::from_secs(120))
}

/// A process-wide client for the IMS JSON feeds. Cloning is cheap (it is reference counted),
/// and reuse keeps connections and TLS sessions alive between refreshes.
pub(crate) fn client() -> Result<Client, Error> {
    static CLIENT: OnceLock<Client> = OnceLock::new();
    if let Some(client) = CLIENT.get() {
        return Ok(client.clone());
    }
    let built = builder().build()?;
    Ok(CLIENT.get_or_init(|| built).clone())
}
