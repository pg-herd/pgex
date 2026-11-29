use super::{PostgresTestDatabase, sync_command};
use anyhow::{Context, Result};
use pgex::connection::{Client, Row};
use std::{process::Stdio, time::Duration};

#[tokio::test]
async fn queued_source_ddl_fails_copy_before_destination_changes() -> Result<()> {
    let (source, target) =
        tokio::try_join!(PostgresTestDatabase::start(), PostgresTestDatabase::start())?;
    let connector = source.connector().await?;
    let observer = connector.connect().await?;
    let target_connector = target.connector().await?;
    let gate = target_connector.connect().await?;
    let target_session = target_connector.connect().await?;
    let schema = "CREATE TABLE public.items(id int) PARTITION BY RANGE (id);
        CREATE TABLE public.items_leaf PARTITION OF public.items DEFAULT";
    observer.client().batch_execute(schema).await?;
    target_session.client().batch_execute(schema).await?;
    observer
        .client()
        .batch_execute("INSERT INTO public.items VALUES (42)")
        .await?;

    for snapshot_mode in ["shared", "per-statement"] {
        let queued_relation = "items_leaf";
        target_session
            .client()
            .batch_execute("TRUNCATE public.items; INSERT INTO public.items VALUES (-1)")
            .await?;
        // Pause after source discovery and before any COPY worker starts.
        gate.client()
            .batch_execute("BEGIN; LOCK TABLE public.items IN ACCESS EXCLUSIVE MODE")
            .await?;
        let mut command = sync_command(&source, &source.connection_string, &target);
        command.args([
            "--tables",
            "public.items",
            "--source-snapshot",
            snapshot_mode,
        ]);
        let child = command
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        waiting_relation_lock(target_session.client(), "items_leaf", "AccessShareLock").await?;

        let ddl = connector.connect().await?;
        let alteration = tokio::spawn(async move {
            ddl.client()
                .batch_execute(&format!(
                    "ALTER TABLE public.{queued_relation} ALTER COLUMN id SET DEFAULT 123"
                ))
                .await
        });
        waiting_relation_lock(observer.client(), queued_relation, "AccessExclusiveLock").await?;
        gate.client().batch_execute("ROLLBACK").await?;
        let output = tokio::time::timeout(Duration::from_secs(5), child.wait_with_output())
            .await
            .context("COPY worker waited behind queued DDL")??;
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success());
        assert!(
            error.contains(r#"Acquire source COPY lock on "public"."items_leaf" without waiting"#)
                && error.contains("could not obtain lock"),
            "{error}"
        );
        tokio::time::timeout(Duration::from_secs(5), alteration).await???;
        let id: i32 = target_session
            .client()
            .query_one("SELECT id FROM public.items", &[])
            .await?
            .try_get(0)?;
        assert_eq!(id, -1);

        let retry = command.output().await?;
        assert!(
            retry.status.success(),
            "{}",
            String::from_utf8_lossy(&retry.stderr)
        );
        let id: i32 = target_session
            .client()
            .query_one("SELECT id FROM public.items", &[])
            .await?
            .try_get(0)?;
        assert_eq!(id, 42);
    }
    Ok(())
}

#[tokio::test]
async fn later_blocked_source_reader_rolls_back_copies_after_committed_truncate() -> Result<()> {
    let (source, target) =
        tokio::try_join!(PostgresTestDatabase::start(), PostgresTestDatabase::start())?;
    let src = source.connector().await?.connect().await?;
    let dst = target.connector().await?.connect().await?;
    let observer = target.connector().await?.connect().await?;
    for (db, value) in [(&src, 1), (&dst, -1)] {
        db.client()
            .batch_execute(&format!(
                "CREATE TABLE a(id int); CREATE TABLE b(id int);
             INSERT INTO a VALUES({value}); INSERT INTO b VALUES({value})"
            ))
            .await?;
    }
    // Pause the destination truncate after the planner acquired both source locks.
    dst.client()
        .batch_execute("BEGIN; LOCK TABLE a IN ACCESS EXCLUSIVE MODE")
        .await?;
    let child = sync_command(&source, &source.connection_string, &target)
        .args(["--tables", "public.a,public.b", "--target-truncate"])
        .kill_on_drop(true)
        .stderr(Stdio::piped())
        .spawn()?;
    waiting_relation_lock(observer.client(), "a", "AccessExclusiveLock").await?;
    let ddl = source.connector().await?.connect().await?;
    let queued = tokio::spawn(async move {
        ddl.client()
            .batch_execute("ALTER TABLE b ADD COLUMN extra int")
            .await
    });
    waiting_relation_lock(src.client(), "b", "AccessExclusiveLock").await?;
    dst.client().batch_execute("ROLLBACK").await?;
    let output = tokio::time::timeout(Duration::from_secs(10), child.wait_with_output()).await??;
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success() && error.contains(r#"Acquire source COPY lock on "public"."b""#),
        "{error}"
    );
    tokio::time::timeout(Duration::from_secs(5), queued).await???;
    let rows = dst
        .client()
        .query_one("SELECT ARRAY(TABLE a), ARRAY(TABLE b)", &[])
        .await?;
    assert!(rows.get::<Vec<i32>, _>(0).is_empty());
    assert!(rows.get::<Vec<i32>, _>(1).is_empty());
    Ok(())
}

async fn waiting_relation_lock(observer: &Client, relation: &str, mode: &str) -> Result<i32> {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let rows = observer
                .query(
                    "SELECT pid FROM pg_locks WHERE relation=to_regclass($1::text)
                 AND mode=$2::text AND NOT granted",
                    &[&relation, &mode],
                )
                .await?;
            if let Some(row) = rows.first() {
                return anyhow::Ok(row.try_get(0)?);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .with_context(|| format!("Waiting for {mode} on {relation}"))?
}
