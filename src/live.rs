//! The real machine behind [`crate::services`]. The only module that may allow
//! `clippy::disallowed_methods`.
#![allow(clippy::disallowed_methods)]

use std::io::{self, Read};
use std::path::Path;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};

use crate::Error;
use crate::services::{Clock, Fs, Http, StoredFile};

static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

pub(crate) struct LiveHost;

/// Read at most `limit` bytes; `None` if there are more.
fn read_bounded(source: impl Read, limit: u64) -> io::Result<Option<Vec<u8>>> {
    let mut bytes = Vec::new();
    let read = source
        .take(limit.saturating_add(1))
        .read_to_end(&mut bytes)?;
    Ok(u64::try_from(read)
        .is_ok_and(|n| n <= limit)
        .then_some(bytes))
}

impl Fs for LiveHost {
    fn read(&self, path: &Path, limit: u64) -> io::Result<StoredFile> {
        let file = std::fs::File::open(path)?;
        let modified = file.metadata()?.modified().ok();
        let bytes = read_bounded(file, limit)?
            .ok_or_else(|| io::Error::from(io::ErrorKind::FileTooLarge))?;
        Ok(StoredFile { bytes, modified })
    }

    fn replace(&self, path: &Path, bytes: &[u8]) -> io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension(format!(
            "{}.{}.tmp",
            std::process::id(),
            NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
        ));
        let result = std::fs::write(&tmp, bytes).and_then(|()| std::fs::rename(&tmp, path));
        if result.is_err()
            && let Err(error) = std::fs::remove_file(&tmp)
        {
            tracing::debug!(%error, path = %tmp.display(), "could not remove temporary file");
        }
        result
    }
}

impl Clock for LiveHost {
    fn wall(&self) -> SystemTime {
        SystemTime::now()
    }

    fn monotonic(&self) -> Duration {
        static START: OnceLock<Instant> = OnceLock::new();
        START.get_or_init(Instant::now).elapsed()
    }
}

/// Short timeouts and no redirects: this is on the request path of the server's routes.
pub(crate) fn on_demand_client() -> Result<reqwest::blocking::Client, Error> {
    static CLIENT: OnceLock<reqwest::blocking::Client> = OnceLock::new();
    if let Some(client) = CLIENT.get() {
        return Ok(client.clone());
    }
    let built = crate::http::builder()
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(15))
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    Ok(CLIENT.get_or_init(|| built).clone())
}

impl Http for LiveHost {
    fn get(&self, url: &str, limit: u64) -> Result<Vec<u8>, Error> {
        let response = on_demand_client()?.get(url).send()?.error_for_status()?;
        read_bounded(response, limit)?.ok_or_else(|| Error::Json("IMS response too large".into()))
    }
}

#[cfg(test)]
mod tests;
