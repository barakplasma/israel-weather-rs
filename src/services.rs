//! What this crate touches outside itself, as traits. Code that takes a service can only do
//! what that service offers, and tests pass an in-memory one. The real ones are in `live`.

use std::io;
use std::path::Path;
use std::time::{Duration, SystemTime};

use crate::Error;

pub(crate) struct StoredFile {
    pub(crate) bytes: Vec<u8>,
    /// `None` where the platform does not record it.
    pub(crate) modified: Option<SystemTime>,
}

pub(crate) trait Fs {
    /// The whole file; an error if it is larger than `limit` bytes.
    fn read(&self, path: &Path, limit: u64) -> io::Result<StoredFile>;
    /// Replace the file in one step, creating its directory. Readers see the old or new content.
    fn replace(&self, path: &Path, bytes: &[u8]) -> io::Result<()>;
}

pub(crate) trait Clock {
    /// Can jump when the system clock is set. Compare it with file times only.
    fn wall(&self) -> SystemTime;
    /// Time since an arbitrary start; never goes back.
    fn monotonic(&self) -> Duration;
}

pub(crate) trait Http {
    /// The body of a successful GET; an error if it is larger than `limit` bytes.
    fn get(&self, url: &str, limit: u64) -> Result<Vec<u8>, Error>;
}
