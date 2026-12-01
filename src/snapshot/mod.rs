mod error;
mod options;
mod session;
mod transaction;

pub use error::SnapshotScopeError;
pub use options::{
    DEFAULT_CLIENT_CONNECTION_CHECK_INTERVAL_MS, DEFAULT_READER_CONNECTION_LIMIT,
    ReaderConnectionLimit, SnapshotOptions,
};
pub(crate) use session::SnapshotReadSessions;
pub use session::{SnapshotReaders, with_source_readers};
pub use transaction::{SnapshotTimeouts, SourceReadMode, with_read_transaction};
