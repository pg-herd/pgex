use std::time::Duration;

use super::PostgresTestDatabase;
use anyhow::Result;
use pgex::{
    connection::{Connector, Row, Session},
    snapshot::{SnapshotOptions, with_source_readers},
    targets::{
        CopyJob, DEFAULT_COMMIT_GROUP_MIB, PostgresTable, PostgresTarget, PostgresTargetOptions,
    },
};

async fn run_job(source: &Connector, destination: &Connector, job: CopyJob) -> Result<()> {
    let target = PostgresTarget::new(
        destination.clone(),
        PostgresTargetOptions {
            no_locks: false,
            workers: 1.try_into()?,
            commit_group_mib: DEFAULT_COMMIT_GROUP_MIB,
            replica_role: false,
            row_security_off: false,
            skip_delete: false,
            truncate: false,
        },
    );
    with_source_readers(
        source,
        None,
        &SnapshotOptions::default(),
        std::future::pending(),
        async |readers| target.copy_jobs(&readers, vec![job]).await,
    )
    .await?;
    Ok(())
}

async fn ids(session: &Session, query: &str) -> Result<Vec<i32>> {
    Ok(session
        .client()
        .query(query, &[])
        .await?
        .iter()
        .map(|row| row.get(0))
        .collect())
}

#[tokio::test]
async fn sync_copies_all_hash_partitions_through_the_root() -> Result<()> {
    let (source, destination) =
        tokio::try_join!(PostgresTestDatabase::start(), PostgresTestDatabase::start())?;
    let mut sync = super::sync_command(&source, &source.connection_string, &destination);
    sync.args(["--tables", "public.events"]);
    let source = source.connector().await?;
    let destination = destination.connector().await?;
    let src = source.connect().await?;
    let dst = destination.connect().await?;
    // Different bounds for the same leaf names guarantee cross-leaf routing.
    for (session, offset) in [(&src, 0), (&dst, 1)] {
        session
            .client()
            .batch_execute("CREATE TABLE events(id int) PARTITION BY HASH (id)")
            .await?;
        for leaf in 0..3 {
            let remainder = (leaf + offset) % 3;
            session.client().batch_execute(&format!(
                "CREATE TABLE leaf{leaf} PARTITION OF events FOR VALUES WITH (MODULUS 3, REMAINDER {remainder})"
            )).await?;
        }
    }
    src.client()
        .batch_execute("INSERT INTO events SELECT generate_series(1,100)")
        .await?;
    // The current sync runner supplies only the root. It must still read every descendant.
    let output = sync.output().await?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        ids(&dst, "SELECT id FROM events ORDER BY id").await?,
        (1..=100).collect::<Vec<_>>()
    );

    Ok(())
}

#[tokio::test]
async fn physical_table_job_excludes_inherited_rows_on_both_sides() -> Result<()> {
    let (source, destination) =
        tokio::try_join!(PostgresTestDatabase::start(), PostgresTestDatabase::start())?;
    let source = source.connector().await?;
    let destination = destination.connector().await?;
    let src = source.connect().await?;
    let dst = destination.connect().await?;
    for (session, value) in [(&src, 1), (&dst, -1)] {
        session
            .client()
            .batch_execute(&format!(
                "CREATE TABLE parent(id int);
            CREATE TABLE child() INHERITS(parent);
            INSERT INTO parent VALUES ({value}); INSERT INTO child VALUES (2 * {value})"
            ))
            .await?;
    }
    src.client()
        .batch_execute("BEGIN; LOCK TABLE ONLY child IN ACCESS EXCLUSIVE MODE")
        .await?;
    tokio::time::timeout(
        Duration::from_secs(10),
        run_job(
            &source,
            &destination,
            CopyJob::Table(PostgresTable {
                name: "public.parent".parse()?,
                columns: vec!["id".into()],
                copy_filter: None,
                delete_filter: None,
            }),
        ),
    )
    .await??;
    src.client().batch_execute("ROLLBACK").await?;
    assert_eq!(ids(&dst, "SELECT id FROM ONLY parent").await?, [1]);
    assert_eq!(ids(&dst, "SELECT id FROM ONLY child").await?, [-2]);
    Ok(())
}
