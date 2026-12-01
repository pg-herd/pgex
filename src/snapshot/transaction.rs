use anyhow::{Context, Result};

use crate::connection::Session;

use super::SnapshotScopeError;

#[derive(Clone, Copy, Debug, Default)]
pub struct SnapshotTimeouts {
    /// Maximum transaction lifetime in milliseconds (PostgreSQL 17+).
    /// Zero disables the timeout.
    pub transaction_ms: u32,
    /// Maximum idle time between commands in the transaction, in milliseconds.
    /// Zero disables the timeout.
    pub idle_in_transaction_ms: u32,
}

#[derive(Clone, Copy)]
pub enum SourceReadMode {
    SharedSnapshot,
    ReadCommitted,
}

/// Run work in a read-only transaction on a dedicated session.
/// Roll back and close the session when work returns. Cancellation drops the session.
pub async fn with_read_transaction<T, E>(
    session: Session,
    client_connection_check_interval_ms: u32,
    timeouts: SnapshotTimeouts,
    mode: SourceReadMode,
    work: impl AsyncFnOnce(&Session) -> Result<T, SnapshotScopeError<E>>,
) -> Result<T, SnapshotScopeError<E>> {
    let result = match begin_read_transaction(
        &session,
        client_connection_check_interval_ms,
        timeouts,
        mode,
    )
    .await
    {
        Ok(()) => {
            let result = work(&session).await;
            // A disconnected source has already lost its transaction.
            if matches!(&result, Err(SnapshotScopeError::SourceLost(_))) {
                result
            } else {
                match session
                    .client()
                    .batch_execute("ROLLBACK")
                    .await
                    .context("Roll back source reader")
                {
                    Ok(()) => result,
                    Err(error) => Err(SnapshotScopeError::Rollback {
                        error,
                        prior_failure: result.err().map(Box::new),
                    }),
                }
            }
        }
        Err(error) => Err(SnapshotScopeError::Setup(error)),
    };
    session.close().await;
    result
}

async fn begin_read_transaction(
    session: &Session,
    client_connection_check_interval_ms: u32,
    timeouts: SnapshotTimeouts,
    mode: SourceReadMode,
) -> Result<()> {
    let interval_ms = i32::try_from(client_connection_check_interval_ms)
        .context("client_connection_check_interval must fit in a PostgreSQL integer")?;
    // Set these on the dedicated snapshot connection before BEGIN. PostgreSQL
    // may keep an already running transaction timer when its value changes.
    configure_timeouts(session, timeouts).await?;
    // SET LOCAL can run before snapshot import without acquiring a snapshot.
    let isolation = match mode {
        SourceReadMode::SharedSnapshot => "REPEATABLE READ",
        SourceReadMode::ReadCommitted => "READ COMMITTED",
    };
    let client = session.client();
    let begun = client
        .batch_execute(&format!(
            "BEGIN ISOLATION LEVEL {isolation} READ ONLY; \
             SET LOCAL client_connection_check_interval = {interval_ms}"
        ))
        .await
        .context("Begin read-only source transaction and set client_connection_check_interval");
    if let Err(error) = begun {
        return match client.batch_execute("ROLLBACK").await {
            Ok(()) => Err(error),
            Err(cleanup) => Err(error.context(format!("Rollback also failed: {cleanup:#}"))),
        };
    }
    Ok(())
}

async fn configure_timeouts(session: &Session, timeouts: SnapshotTimeouts) -> Result<()> {
    let transaction_ms = i32::try_from(timeouts.transaction_ms)
        .context("transaction_timeout must fit in a PostgreSQL integer")?;
    let idle_ms = i32::try_from(timeouts.idle_in_transaction_ms)
        .context("idle_in_transaction_session_timeout must fit in a PostgreSQL integer")?;
    // PostgreSQL versions before 17 only support the idle timeout.
    session
        .client()
        .query_one(
            "SELECT CASE WHEN $1 <> 0 OR pg_catalog.current_setting('transaction_timeout', true) IS NOT NULL
                    THEN pg_catalog.set_config('transaction_timeout', $1::pg_catalog.int4::pg_catalog.text, false)
                    END,
                    pg_catalog.set_config('idle_in_transaction_session_timeout', $2::pg_catalog.int4::pg_catalog.text, false)",
            &[&transaction_ms, &idle_ms],
        )
        .await
        .context("Set source snapshot transaction timeouts (a nonzero transaction timeout requires PostgreSQL 17+)" )?;
    Ok(())
}
