use std::{num::NonZeroUsize, str::FromStr};

use anyhow::{Result, ensure};
use tokio::sync::Semaphore;

use super::transaction::SnapshotTimeouts;

pub const DEFAULT_CLIENT_CONNECTION_CHECK_INTERVAL_MS: u32 = 1_000;
pub const DEFAULT_READER_CONNECTION_LIMIT: ReaderConnectionLimit =
    ReaderConnectionLimit(NonZeroUsize::new(8).unwrap());

/// A positive source reader count that fits in the reader semaphore.
#[derive(Clone, Copy)]
pub struct ReaderConnectionLimit(NonZeroUsize);

impl ReaderConnectionLimit {
    pub const MIN: Self = Self(NonZeroUsize::MIN);

    pub fn new(limit: NonZeroUsize) -> Result<Self> {
        ensure!(
            limit.get() <= Semaphore::MAX_PERMITS,
            "Source reader connection limit must be at most {}",
            Semaphore::MAX_PERMITS
        );
        Ok(Self(limit))
    }

    pub fn get(self) -> usize {
        self.0.get()
    }

    pub(super) fn as_nonzero(self) -> NonZeroUsize {
        self.0
    }
}

impl FromStr for ReaderConnectionLimit {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self> {
        Self::new(value.parse()?)
    }
}

pub struct SnapshotOptions {
    pub client_connection_check_interval_ms: u32,
    pub reader_connection_limit: ReaderConnectionLimit,
    pub row_security_off: bool,
    pub exporter_timeouts: SnapshotTimeouts,
    pub reader_timeouts: SnapshotTimeouts,
}

impl Default for SnapshotOptions {
    fn default() -> Self {
        Self {
            client_connection_check_interval_ms: DEFAULT_CLIENT_CONNECTION_CHECK_INTERVAL_MS,
            reader_connection_limit: DEFAULT_READER_CONNECTION_LIMIT,
            row_security_off: false,
            exporter_timeouts: SnapshotTimeouts::default(),
            reader_timeouts: SnapshotTimeouts::default(),
        }
    }
}
