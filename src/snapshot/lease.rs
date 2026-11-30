use std::num::NonZeroUsize;

use anyhow::{Context, Result};

use crate::connection::Session;

use super::transaction::SnapshotTimeouts;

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

/// Holds the source transaction that keeps the snapshot available for COPY readers.
pub struct SnapshotLease {
    exporter: Session,
    snapshot_id: Option<String>,
}

impl SnapshotLease {
    pub(super) fn new(exporter: Session, snapshot_id: Option<String>) -> Self {
        Self {
            exporter,
            snapshot_id,
        }
    }

    pub fn snapshot_id(&self) -> Option<&str> {
        self.snapshot_id.as_deref()
    }

    pub async fn wait_for_source_loss(&self) -> anyhow::Error {
        self.exporter
            .client()
            .wait_for_disconnect()
            .await
            .context("Source coordinator session disconnected")
    }

    pub async fn finish(self) -> Result<()> {
        close_exporter(self.exporter).await
    }
}

pub(super) async fn close_exporter(exporter: Session) -> Result<()> {
    let rollback = exporter
        .client()
        .batch_execute("ROLLBACK")
        .await
        .context("Roll back source coordinator transaction");
    exporter.close().await;
    rollback
}
