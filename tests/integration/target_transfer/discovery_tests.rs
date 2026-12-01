use anyhow::Result;
use pgex::connection::{Client, Row};

use super::{PostgresTestDatabase, sync_command};
use crate::postgres::sql_state;

#[tokio::test]
async fn partial_hash_truncate_commits_before_copy_and_copy_failure_rolls_back_leaves() -> Result<()>
{
    let (source, mut target) =
        tokio::try_join!(PostgresTestDatabase::start(), PostgresTestDatabase::start())?;
    let src = source.connector().await?.connect().await?;
    let dst = target.connector().await?.connect().await?;
    let schema = "CREATE TABLE events(id int, payload int) PARTITION BY HASH(id);
        CREATE TABLE e0 PARTITION OF events FOR VALUES WITH (modulus 3, remainder 0);
        CREATE TABLE e1 PARTITION OF events FOR VALUES WITH (modulus 3, remainder 1);
        CREATE TABLE e2 PARTITION OF events FOR VALUES WITH (modulus 3, remainder 2)";
    for session in [&src, &dst] {
        session.client().batch_execute(schema).await?;
    }
    src.client()
        .batch_execute(
            "INSERT INTO events SELECT i, 1 FROM generate_series(1,100) i;
        UPDATE e1 SET payload=2",
        )
        .await?;
    dst.client()
        .batch_execute(
            "INSERT INTO events SELECT i, -1 FROM generate_series(1,100) i;
        ALTER TABLE events ADD CONSTRAINT reject_second_leaf CHECK (payload <> 2)",
        )
        .await?;
    let rows = async |client: &Client, sql: &str| -> Result<Vec<(i32, i32, String)>> {
        client
            .query(sql, &[])
            .await?
            .iter()
            .map(|r| Ok((r.try_get(0)?, r.try_get(1)?, r.try_get(2)?)))
            .collect()
    };
    let scan = "SELECT id,payload,tableoid::regclass::text FROM events ORDER BY id";
    let selected: Vec<_> = rows(src.client(), scan)
        .await?
        .into_iter()
        .filter(|r| r.2 != "e2")
        .collect();
    assert!(selected.iter().any(|r| r.2 == "e1") && selected.iter().any(|r| r.2 == "e0"));
    let source_url = format!(
        "{}?options=-c%20log_statement%3Dall",
        source.connection_string
    );
    target
        .connection_string
        .push_str("?options=-c%20log_statement%3Dall");
    for fail in [true, false] {
        if !fail {
            dst.client()
                .batch_execute("ALTER TABLE events DROP CONSTRAINT reject_second_leaf")
                .await?;
        }
        let src_before = source.stderr().await?;
        let dst_before = target.stderr().await?;
        let output = sync_command(&source, &source_url, &target)
            .args(["--tables", "public.e0,public.e1", "--target-truncate"])
            .output()
            .await?;
        let error = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.success(), !fail, "{error}");
        if fail {
            assert!(error.contains("reject_second_leaf"), "{error}");
        }
        assert_eq!(
            &rows(dst.client(), scan).await?,
            if fail { &[][..] } else { &selected[..] }
        );
        let source_log = source.stderr().await?;
        let reads: Vec<_> = source_log[src_before.len()..]
            .lines()
            .filter(|line| line.contains("COPY (SELECT") && line.contains(" TO STDOUT"))
            .collect();
        assert_eq!(reads.len(), 2, "{reads:?}");
        for leaf in ["e0", "e1"] {
            assert!(
                reads
                    .iter()
                    .any(|line| line.contains(&format!(r#"FROM ONLY "public"."{leaf}""#))),
                "{reads:?}"
            );
        }
        let target_log = target.stderr().await?;
        let log = &target_log[dst_before.len()..];
        let truncates: Vec<_> = log
            .lines()
            .filter(|l| l.contains("statement: TRUNCATE"))
            .collect();
        assert_eq!(truncates.len(), 1, "{log}");
        let statements: Vec<_> = log
            .lines()
            .filter_map(|line| line.split_once("statement: ").map(|(_, sql)| sql))
            .filter(|sql| {
                matches!(*sql, "BEGIN" | "COMMIT" | "ROLLBACK")
                    || sql.starts_with("TRUNCATE ")
                    || sql.starts_with("COPY ")
            })
            .collect();
        assert_eq!(statements.len(), 7, "{statements:?}");
        assert_eq!(statements[0], "BEGIN");
        assert_eq!(statements[1], r#"TRUNCATE "public"."events""#);
        assert_eq!(statements[2..4], ["COMMIT", "BEGIN"]);
        assert!(
            statements[4..6]
                .iter()
                .all(|sql| sql.starts_with(r#"COPY "public"."events" "#))
        );
        assert_eq!(statements[6], if fail { "ROLLBACK" } else { "COMMIT" });
    }
    Ok(())
}

#[tokio::test]
async fn standby_sync_omits_unlogged_rows_for_full_and_explicit_selection() -> Result<()> {
    let schema = "CREATE TABLE durable(id integer); CREATE UNLOGGED TABLE scratch(id integer);";
    let seed = format!("{schema} INSERT INTO durable VALUES(42); INSERT INTO scratch VALUES(99)");
    let (source, target) = tokio::try_join!(
        PostgresTestDatabase::start_standby(&seed),
        PostgresTestDatabase::start_pg18()
    )?;
    let src = source.connector().await?.connect().await?;
    let dst = target.connector().await?.connect().await?;
    assert!(
        src.client()
            .query_one("SELECT pg_is_in_recovery()", &[])
            .await?
            .get::<bool, _>(0)
    );
    let error = src
        .client()
        .query_one("SELECT count(*) FROM scratch", &[])
        .await
        .unwrap_err();
    assert_eq!(sql_state(&error).as_deref(), Some("0A000"));
    dst.client().batch_execute(schema).await?;
    for tables in [
        None,
        Some("public.durable,public.scratch"),
        Some("public.scratch"),
    ] {
        dst.client().batch_execute("TRUNCATE durable,scratch; INSERT INTO durable VALUES(-1); INSERT INTO scratch VALUES(-2)").await?;
        let mut cmd = sync_command(&source, &source.connection_string, &target);
        if let Some(tables) = tables {
            cmd.args(["--tables", tables]);
        }
        let output = cmd.output().await?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let row = dst
            .client()
            .query_one("SELECT ARRAY(TABLE durable),ARRAY(TABLE scratch)", &[])
            .await?;
        assert_eq!(
            row.get::<Vec<i32>, _>(0),
            [if tables == Some("public.scratch") {
                -1
            } else {
                42
            }]
        );
        assert_eq!(row.get::<Vec<i32>, _>(1), [-2]);
    }
    Ok(())
}

#[tokio::test]
async fn skipping_a_filtered_extension_leaf_preserves_its_destination_rows() -> Result<()> {
    let (source, target) =
        tokio::try_join!(PostgresTestDatabase::start(), PostgresTestDatabase::start())?;
    let src = source.connector().await?.connect().await?;
    let dst = target.connector().await?.connect().await?;
    let schema = "CREATE TABLE settings(id int) PARTITION BY HASH(id);
        CREATE TABLE installed PARTITION OF settings FOR VALUES WITH (modulus 2,remainder 0);
        CREATE TABLE regular PARTITION OF settings FOR VALUES WITH (modulus 2,remainder 1)";
    for session in [&src, &dst] {
        session.client().batch_execute(schema).await?;
    }
    src.client()
        .batch_execute(
            "ALTER EXTENSION plpgsql ADD TABLE installed;
        UPDATE pg_extension SET extconfig=ARRAY['installed'::regclass::oid],
            extcondition=ARRAY['WHERE id > 0'] WHERE extname='plpgsql';
        INSERT INTO settings SELECT i FROM generate_series(1,30) i",
        )
        .await?;
    dst.client()
        .batch_execute("INSERT INTO settings SELECT i FROM generate_series(-30,-1) i")
        .await?;
    let installed_rows = async || -> Result<Vec<i32>> {
        Ok(dst
            .client()
            .query_one("SELECT ARRAY(SELECT id FROM installed ORDER BY id)", &[])
            .await?
            .get(0))
    };
    let before = installed_rows().await?;
    assert!(!before.is_empty());
    let truncate = sync_command(&source, &source.connection_string, &target)
        .arg("--target-truncate")
        .output()
        .await?;
    let error = String::from_utf8_lossy(&truncate.stderr);
    assert!(
        !truncate.status.success() && error.contains("some selected leaves have no COPY job"),
        "{error}"
    );
    assert_eq!(installed_rows().await?, before);
    let output = sync_command(&source, &source.connection_string, &target)
        .output()
        .await?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success() && stderr.contains(r#"skipping "public"."installed""#),
        "{stderr}"
    );
    assert_eq!(
        installed_rows().await?,
        before,
        "a DELETE issued for the sibling partition cleared the skipped leaf"
    );
    Ok(())
}

#[tokio::test]
async fn invalid_selection_and_blocked_discovery_leave_real_destination_untouched() -> Result<()> {
    let (source, mut target) =
        tokio::try_join!(PostgresTestDatabase::start(), PostgresTestDatabase::start())?;
    let src = source.connector().await?.connect().await?;
    let dst = target.connector().await?.connect().await?;
    src.client()
        .batch_execute("CREATE TABLE valid(id int); CREATE VIEW invalid AS SELECT 1")
        .await?;
    dst.client()
        .batch_execute("CREATE TABLE valid(id int); INSERT INTO valid VALUES(-1)")
        .await?;
    target
        .connection_string
        .push_str("?options=-c%20log_statement%3Dall");
    for (tables, diagnostic) in [
        (
            "public.valid,public.invalid",
            "is not a plain or partitioned table",
        ),
        ("public.valid", "lock timeout"),
    ] {
        if tables == "public.valid" {
            src.client()
                .batch_execute("BEGIN; LOCK TABLE valid IN ACCESS EXCLUSIVE MODE")
                .await?;
        }
        let output = sync_command(&source, &source.connection_string, &target)
            .args(["--tables", tables, "--source-lock-wait-timeout-ms", "200"])
            .output()
            .await?;
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(
            !output.status.success() && error.contains(diagnostic),
            "{error}"
        );
    }
    src.client().batch_execute("ROLLBACK").await?;
    let log = target.stderr().await?;
    assert!(
        !["DELETE FROM", "TRUNCATE", "COPY "]
            .iter()
            .any(|stmt| log.contains(stmt)),
        "{log}"
    );
    let row = dst
        .client()
        .query_one("SELECT ARRAY(TABLE valid)", &[])
        .await?;
    assert_eq!(row.get::<Vec<i32>, _>(0), [-1]);
    Ok(())
}

#[tokio::test]
async fn primary_sync_uses_discovered_columns_and_copies_unlogged_and_zero_column_rows()
-> Result<()> {
    let (source, target) =
        tokio::try_join!(PostgresTestDatabase::start(), PostgresTestDatabase::start())?;
    let src = source.connector().await?.connect().await?;
    let dst = target.connector().await?.connect().await?;
    src.client()
        .batch_execute(
            "CREATE UNLOGGED TABLE scratch (
        removed text,id int, total int GENERATED ALWAYS AS (id+1) STORED);
        ALTER TABLE scratch DROP COLUMN removed;
        CREATE TABLE empty_layout ();
        INSERT INTO scratch(id) VALUES(3); INSERT INTO empty_layout DEFAULT VALUES;
        INSERT INTO empty_layout DEFAULT VALUES",
        )
        .await?;
    dst.client()
        .batch_execute(
            "CREATE TABLE scratch(
        total int GENERATED ALWAYS AS (id+10) STORED, id int, note text DEFAULT 'target');
        CREATE TABLE empty_layout ();
        INSERT INTO scratch(id) VALUES(-1); INSERT INTO empty_layout DEFAULT VALUES",
        )
        .await?;
    let output = sync_command(&source, &source.connection_string, &target)
        .output()
        .await?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let row = dst
        .client()
        .query_one(
            "SELECT id,total,note,(SELECT count(*) FROM empty_layout) FROM scratch",
            &[],
        )
        .await?;
    assert_eq!((row.get::<i32, _>(0), row.get::<i32, _>(1)), (3, 13));
    assert_eq!(row.get::<String, _>(2), "target");
    assert_eq!(row.get::<i64, _>(3), 2);
    Ok(())
}

#[tokio::test]
async fn zero_column_source_rows_use_the_destination_column_default() -> Result<()> {
    let (source, target) =
        tokio::try_join!(PostgresTestDatabase::start(), PostgresTestDatabase::start())?;
    source
        .connector()
        .await?
        .connect()
        .await?
        .client()
        .batch_execute("CREATE TABLE events (); INSERT INTO events DEFAULT VALUES")
        .await?;
    let dst = target.connector().await?.connect().await?;
    dst.client()
        .batch_execute("CREATE TABLE events (note text DEFAULT 'target default')")
        .await?;
    let output = sync_command(&source, &source.connection_string, &target)
        .args(["--tables", "public.events"])
        .output()
        .await?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let row = dst
        .client()
        .query_one("SELECT note FROM events", &[])
        .await?;
    assert_eq!(row.get::<String, _>(0), "target default");
    Ok(())
}
