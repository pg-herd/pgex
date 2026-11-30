mod error;
mod export;
mod session;
mod transaction;

pub use error::SnapshotScopeError;
pub(crate) use export::export_snapshot;
pub(crate) use session::SnapshotReadSessions;
pub use session::{SnapshotReaders, with_source_readers};
pub use transaction::{SnapshotTimeouts, SourceReadMode};

use std::num::NonZeroUsize;

pub const DEFAULT_CLIENT_CONNECTION_CHECK_INTERVAL_MS: u32 = 1_000;
pub const DEFAULT_READER_CONNECTION_LIMIT: NonZeroUsize = NonZeroUsize::new(8).unwrap();

pub struct SnapshotOptions {
    pub client_connection_check_interval_ms: u32,
    pub reader_connection_limit: NonZeroUsize,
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

/// Wait for an idle snapshot session to lose its PostgreSQL connection.
pub async fn wait_for_snapshot_disconnect(session: &crate::connection::Session) -> anyhow::Error {
    session.client().wait_for_disconnect().await
}
