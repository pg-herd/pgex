use super::{PostgresTestDatabase, sync_command};
use crate::postgres::sql_state;
use anyhow::{Context, Result};
use pgex::connection::{Client, Row};
use std::{process::Stdio, time::Duration};

#[tokio::test]
async fn uses_shared_snapshot_by_default_and_applies_explicit_snapshot_modes() -> Result<()> {
    let (source, target) =
        tokio::try_join!(PostgresTestDatabase::start(), PostgresTestDatabase::start())?;
    let source_session = source.connector().await?.connect().await?;
    let target_session = target.connector().await?.connect().await?;
    let schema = "CREATE TABLE public.items (id integer PRIMARY KEY, isolation text)";
    source_session.client().batch_execute(schema).await?;
    target_session.client().batch_execute(schema).await?;
    source_session
        .client()
        .batch_execute(
            "INSERT INTO public.items VALUES (1, 'read committed'), (2, 'repeatable read')",
        )
        .await?;

    let config = tempfile::NamedTempFile::new()?;
    std::fs::write(config.path(), "source: {snapshot: {mode: per-statement}}")?;
    let config_path = config.path().to_str().context("Read test config path")?;

    for (snapshot_args, expected_id) in [
        (&[][..], 2),
        (&["--source-snapshot", "per-statement"][..], 1),
        (&["--config", config_path][..], 1),
        (
            &["--config", config_path, "--source-snapshot", "shared"][..],
            2,
        ),
    ] {
        target_session
            .client()
            .batch_execute("TRUNCATE public.items")
            .await?;
        let output = sync_command(&source, &source.connection_string, &target)
            .args([
                "--tables",
                "public.items",
                "--where",
                "isolation = pg_catalog.current_setting('transaction_isolation')",
                "--target-skip-delete",
            ])
            .args(snapshot_args)
            .output()
            .await?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let rows = target_session
            .client()
            .query("SELECT id FROM public.items ORDER BY id", &[])
            .await?;
        let ids: Vec<i32> = rows.iter().map(|row| row.get(0)).collect();
        assert_eq!(ids, [expected_id]);
    }

    source_session.close().await;
    target_session.close().await;
    Ok(())
}

#[tokio::test]
async fn exporter_timeout_during_copy_closes_workers_and_restores_destination_rows() -> Result<()> {
    verify_source_loss_during_copy(false).await
}

#[tokio::test]
async fn losing_planner_locks_during_copy_rolls_back_and_closes_workers() -> Result<()> {
    verify_source_loss_during_copy(true).await
}

async fn verify_source_loss_during_copy(terminate_planner: bool) -> Result<()> {
    let (source, target) =
        tokio::try_join!(PostgresTestDatabase::start(), PostgresTestDatabase::start())?;
    let source_session = source.connector().await?.connect().await?;
    let target_session = target.connector().await?.connect().await?;
    let source_observer = source_session.client();
    let target_observer = target_session.client();
    let schema = "CREATE TABLE public.events (company_id integer, id integer, payload text)";
    source_observer.batch_execute(schema).await?;
    target_observer.batch_execute(schema).await?;
    source_observer
        .batch_execute(
            "INSERT INTO public.events SELECT 1, id, repeat('x', 8192)
                FROM generate_series(1, 128) AS id;
             CREATE ROLE slow_copy_reader;
             GRANT SELECT ON public.events TO slow_copy_reader;
             CREATE FUNCTION public.pause_copy(id integer) RETURNS boolean LANGUAGE plpgsql AS $$
             BEGIN
                 IF id = 97 THEN
                     PERFORM pg_sleep(30);
                 END IF;
                 RETURN true;
             END
             $$;
             ALTER TABLE public.events ENABLE ROW LEVEL SECURITY;
             CREATE POLICY pause_copy ON public.events FOR SELECT TO slow_copy_reader
                 USING (public.pause_copy(id));",
        )
        .await?;
    // A BEFORE INSERT row trigger makes COPY insert rows as they arrive,
    // so pg_stat_progress_copy counts inserted rows before the stream ends.
    target_observer
        .batch_execute(
            "INSERT INTO public.events VALUES (1, -1, 'original'), (2, -2, 'other tenant');
             CREATE FUNCTION public.insert_one_at_a_time() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN
                 RETURN NEW;
             END
             $$;
             CREATE TRIGGER insert_one_at_a_time BEFORE INSERT ON public.events
                 FOR EACH ROW EXECUTE FUNCTION public.insert_one_at_a_time();",
        )
        .await?;

    // Run the source COPY as a non-owner so its SELECT policy pauses the stream.
    let source_url = format!(
        "{}?options=-c%20role%3Dslow_copy_reader",
        source.connection_string
    );
    let child = sync_command(&source, &source_url, &target)
        .args(["--where", "company_id = 1"])
        .args([
            "--tables",
            "public.events",
            "--source-exporter-idle-in-transaction-timeout-ms",
            if terminate_planner { "0" } else { "4000" },
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;

    let progress = wait_for_partial_copy(target_observer);
    let done = child.wait_with_output();
    tokio::pin!(done);
    tokio::select! {
        output = &mut done => anyhow::bail!("pgex exited before partial COPY: {}", String::from_utf8_lossy(&output?.stderr)),
        result = progress => result?,
    }
    let source_copy_is_paused: bool = source_observer
        .query_one(
            "SELECT EXISTS (
                 SELECT FROM pg_stat_activity
                 WHERE wait_event = 'PgSleep' AND query LIKE 'COPY % TO STDOUT %'
             )",
            &[],
        )
        .await?
        .try_get(0)?;
    assert!(
        source_copy_is_paused,
        "Expected source COPY to still be running"
    );
    let planner_holds_lock: bool = source_observer
        .query_one(
            "SELECT EXISTS (
                 SELECT FROM pg_locks l JOIN pg_stat_activity a USING (pid)
                 WHERE l.relation = 'public.events'::regclass
                   AND l.mode = 'AccessShareLock' AND l.granted
                   AND a.state = 'idle in transaction'
             )",
            &[],
        )
        .await?
        .try_get(0)?;
    assert!(planner_holds_lock, "Planner released the lock during COPY");
    let original_row = target_observer
        .query_one(
            "SELECT id FROM public.events WHERE company_id = 1 FOR UPDATE NOWAIT",
            &[],
        )
        .await;
    assert!(
        matches!(&original_row, Err(error) if sql_state(error).as_deref() == Some("55P03")),
        "Expected the original row to be locked by the worker's DELETE, got {original_row:?}"
    );

    if terminate_planner {
        let terminated = source_observer.query_one(
            "SELECT pg_terminate_backend(a.pid) FROM pg_stat_activity a JOIN pg_locks l USING (pid)
             WHERE l.relation='public.events'::regclass AND l.mode='AccessShareLock' AND l.granted
             AND a.state='idle in transaction'", &[]).await?;
        assert!(terminated.get::<bool, _>(0));
    }
    let output = tokio::time::timeout(Duration::from_secs(8), done)
        .await
        .context("pgex kept running after the exporter timeout")??;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    if terminate_planner {
        assert!(
            stderr.contains("Source planner lost its table locks"),
            "{stderr}"
        );
    } else {
        assert!(
            stderr.contains("Source planner lost its table locks")
                && stderr.contains("idle-in-transaction timeout"),
            "{stderr}"
        );
    }

    tokio::try_join!(
        wait_for_sync_sessions_to_close(source_observer),
        wait_for_sync_sessions_to_close(target_observer)
    )?;
    let rows = target_observer
        .query(
            "SELECT id, payload FROM public.events ORDER BY company_id",
            &[],
        )
        .await?;
    let rows: Vec<_> = rows
        .iter()
        .map(|row| (row.get::<i32, _>(0), row.get::<&str, _>(1)))
        .collect();
    assert_eq!(rows, [(-1, "original"), (-2, "other tenant")]);
    Ok(())
}

async fn wait_for_partial_copy(observer: &Client) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let partial: bool = observer
                .query_one(
                    "SELECT EXISTS (
                         SELECT FROM pg_stat_progress_copy
                         WHERE relid = 'public.events'::regclass AND command = 'COPY FROM'
                           AND tuples_processed BETWEEN 1 AND 127
                     )",
                    &[],
                )
                .await?
                .try_get(0)?;
            if partial {
                return Ok::<_, pgex::connection::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .context("Destination COPY did not report partial progress")??;
    Ok(())
}

async fn wait_for_sync_sessions_to_close(observer: &Client) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let sessions: i64 = observer
                .query_one(
                    "SELECT count(*) FROM pg_stat_activity
                 WHERE datname = current_database()
                   AND backend_type = 'client backend' AND pid <> pg_backend_pid()",
                    &[],
                )
                .await?
                .try_get(0)?;
            if sessions == 0 {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .context("Sync sessions remained open after exporter timeout")?
}
