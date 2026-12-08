use super::{PostgresTestDatabase, sync_command};
use anyhow::{Context, Result};
use pgex::connection::{Client, Row};

#[tokio::test]
async fn sync_copies_rows_to_their_matching_partitions_and_inheritance_tables() -> Result<()> {
    let (source, mut target) =
        tokio::try_join!(PostgresTestDatabase::start(), PostgresTestDatabase::start())?;
    let src = source.connector().await?.connect().await?;
    let dst = target.connector().await?.connect().await?;
    let schema = "
        CREATE TABLE events (id int PRIMARY KEY, label text) PARTITION BY RANGE (id);
        CREATE TABLE early_events PARTITION OF events FOR VALUES FROM (0) TO (10);
        CREATE TABLE late_events PARTITION OF events FOR VALUES FROM (10) TO (20);
        CREATE TABLE listings (id int) PARTITION BY LIST (id);
        CREATE TABLE first_listings PARTITION OF listings FOR VALUES IN (1, 2);
        CREATE TABLE other_listings PARTITION OF listings FOR VALUES IN (3, 4);
        CREATE TABLE hashed_events (id int) PARTITION BY HASH (id);
        CREATE TABLE hashed_events_0 PARTITION OF hashed_events FOR VALUES WITH (MODULUS 1, REMAINDER 0);
        CREATE TABLE parent (id int);
        CREATE TABLE child () INHERITS (parent);";
    src.client().batch_execute(schema).await?;
    dst.client().batch_execute(schema).await?;
    src.client()
        .batch_execute(
            "
        INSERT INTO events VALUES (1, 'source'), (11, 'source'), (2, 'omit');
        INSERT INTO listings VALUES (1), (3);
        INSERT INTO parent VALUES (100);
        INSERT INTO child VALUES (200);",
        )
        .await?;
    dst.client()
        .batch_execute(
            "
        INSERT INTO events VALUES (1, 'old'), (11, 'old'), (3, 'keep');
        INSERT INTO listings VALUES (2), (4);
        INSERT INTO parent VALUES (-100);
        INSERT INTO child VALUES (-200);",
        )
        .await?;

    let config = tempfile::NamedTempFile::new()?;
    std::fs::write(
        config.path(),
        "
source:
  selection:
    tables: [public.events, public.parent]
    table_filters:
      public.events: {where: \"label = 'source'\"}
target:
  delete_filters:
    public.events: \"label = 'old'\"
",
    )?;
    let result = sync_command(&source, &source.connection_string, &target)
        .arg("--config")
        .arg(config.path())
        .output()
        .await?;
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let row = dst
        .client()
        .query_one(
            "
        SELECT ARRAY(SELECT id FROM ONLY early_events ORDER BY id),
               ARRAY(SELECT id FROM ONLY late_events ORDER BY id),
               ARRAY(SELECT id FROM ONLY parent),
               ARRAY(SELECT id FROM ONLY child)",
            &[],
        )
        .await?;
    assert_eq!(row.get::<Vec<i32>, _>(0), [1, 3]);
    assert_eq!(row.get::<Vec<i32>, _>(1), [11]);
    assert_eq!(row.get::<Vec<i32>, _>(2), [100]);
    assert_eq!(row.get::<Vec<i32>, _>(3), [200]);

    dst.client()
        .batch_execute("UPDATE late_events SET id = 12")
        .await?;
    let result = sync_command(&source, &source.connection_string, &target)
        .args(["--tables", "public.early_events,public.first_listings"])
        .output()
        .await?;
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let row = dst
        .client()
        .query_one(
            "SELECT ARRAY(SELECT id FROM ONLY early_events ORDER BY id),
                ARRAY(SELECT id FROM ONLY late_events),
                ARRAY(SELECT id FROM ONLY first_listings),
                ARRAY(SELECT id FROM ONLY other_listings)",
            &[],
        )
        .await?;
    assert_eq!(row.get::<Vec<i32>, _>(0), [1, 2]);
    assert_eq!(row.get::<Vec<i32>, _>(1), [12]);
    assert_eq!(row.get::<Vec<i32>, _>(2), [1]);
    assert_eq!(row.get::<Vec<i32>, _>(3), [4]);

    // Selecting the list root reloads both its leaves. Selecting an inheritance
    // child reloads its own rows while the parent's rows stay untouched.
    dst.client()
        .batch_execute("UPDATE ONLY parent SET id=-100; UPDATE ONLY child SET id=-200")
        .await?;
    target
        .connection_string
        .push_str("?options=-c%20log_statement%3Dall");
    let before = target.stderr().await?;
    let result = sync_command(&source, &source.connection_string, &target)
        .args([
            "--tables",
            "public.listings,public.child",
            "--target-truncate",
        ])
        .output()
        .await?;
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let row = dst
        .client()
        .query_one(
            "SELECT ARRAY(SELECT id FROM ONLY parent), ARRAY(SELECT id FROM ONLY child),
                ARRAY(TABLE first_listings), ARRAY(TABLE other_listings)",
            &[],
        )
        .await?;
    assert_eq!(row.get::<Vec<i32>, _>(0), [-100]);
    assert_eq!(row.get::<Vec<i32>, _>(1), [200]);
    assert_eq!(row.get::<Vec<i32>, _>(2), [1]);
    assert_eq!(row.get::<Vec<i32>, _>(3), [3]);
    let log = target.stderr().await?;
    let refresh: Vec<_> = log[before.len()..]
        .lines()
        .filter_map(|line| line.split_once("statement: ").map(|(_, sql)| sql))
        .filter(|sql| {
            matches!(*sql, "BEGIN" | "COMMIT")
                || sql.starts_with("TRUNCATE ")
                || sql.starts_with("COPY ")
        })
        .collect();
    assert_eq!(refresh.len(), 8, "{refresh:?}");
    assert_eq!(refresh[0], "BEGIN");
    assert_eq!(
        refresh[1],
        r#"TRUNCATE ONLY "public"."child", ONLY "public"."first_listings", ONLY "public"."other_listings""#
    );
    assert_eq!(refresh[2..4], ["COMMIT", "BEGIN"]);
    for (copy, table) in refresh[4..7]
        .iter()
        .zip(["child", "first_listings", "other_listings"])
    {
        assert!(
            copy.starts_with(&format!(r#"COPY "public"."{table}" "#)),
            "{copy}"
        );
    }
    assert_eq!(refresh[7], "COMMIT");
    Ok(())
}

#[tokio::test]
async fn sync_routes_enum_hash_partitions_on_the_destination() -> Result<()> {
    let (source, mut target) = tokio::try_join!(
        PostgresTestDatabase::start_pg18(),
        PostgresTestDatabase::start_pg18()
    )?;
    let src = source.connector().await?.connect().await?;
    let dst = target.connector().await?.connect().await?;
    dst.client()
        .batch_execute("CREATE TABLE oid_padding (id int)")
        .await?;
    let labels = (0..64)
        .map(|i| format!("'mood_{i}'"))
        .collect::<Vec<_>>()
        .join(", ");
    let schema = format!(
        "
        CREATE TYPE mood AS ENUM ('happy', {labels});
        CREATE TABLE events (state mood, payload int) PARTITION BY HASH (state);
        CREATE TABLE events_0 PARTITION OF events FOR VALUES WITH (MODULUS 2, REMAINDER 0);
        CREATE TABLE events_1 PARTITION OF events FOR VALUES WITH (MODULUS 2, REMAINDER 1);"
    );
    src.client().batch_execute(&schema).await?;
    dst.client().batch_execute(&schema).await?;
    src.client()
        .batch_execute("INSERT INTO events SELECT unnest(enum_range(NULL::mood)), 42")
        .await?;
    dst.client()
        .batch_execute("INSERT INTO events SELECT unnest(enum_range(NULL::mood)), -1")
        .await?;

    let placements = async |client: &Client| -> Result<Vec<(String, String, i32)>> {
        client
            .query(
                "SELECT state::text, tableoid::regclass::text, payload FROM events ORDER BY state",
                &[],
            )
            .await?
            .iter()
            .map(|row| Ok((row.try_get(0)?, row.try_get(1)?, row.try_get(2)?)))
            .collect()
    };
    let source_rows = placements(src.client()).await?;
    let target_rows = placements(dst.client()).await?;
    let (_, source_leaf, _) = source_rows
        .iter()
        .zip(&target_rows)
        .find_map(|(src, dst)| (src.1 != dst.1).then_some(src))
        .context("The fixture must assign at least one enum label to a different leaf")?;
    let selected_leaf = format!("public.{source_leaf}");

    target
        .connection_string
        .push_str("?options=-c%20log_statement%3Dall");
    let partial = sync_command(&source, &source.connection_string, &target)
        .args(["--tables", &selected_leaf])
        .output()
        .await?;
    assert!(
        partial.status.success(),
        "{}",
        String::from_utf8_lossy(&partial.stderr)
    );
    let expected_partial: Vec<_> = source_rows
        .iter()
        .zip(&target_rows)
        .filter(|((_, leaf, _), _)| leaf == source_leaf)
        .map(|(_, (label, leaf, _))| (label.clone(), leaf.clone(), 42))
        .collect();
    assert_eq!(placements(dst.client()).await?, expected_partial);
    let log = target.stderr().await?;
    let copies: Vec<_> = log
        .lines()
        .filter(|line| line.contains("statement: COPY "))
        .collect();
    assert_eq!(copies.len(), 1, "{log}");
    assert!(
        copies[0].contains(r#"statement: COPY "public"."events" "#),
        "{copies:?}"
    );
    let deletes: Vec<_> = log
        .lines()
        .filter(|line| line.contains("DELETE FROM"))
        .collect();
    assert_eq!(deletes.len(), 1, "{log}");
    assert!(
        deletes[0].ends_with(r#"DELETE FROM "public"."events""#),
        "{deletes:?}"
    );

    dst.client()
        .batch_execute(
            "TRUNCATE events;
            INSERT INTO events SELECT unnest(enum_range(NULL::mood)), -1;
            INSERT INTO events VALUES ('happy', 999)",
        )
        .await?;
    let before = target.stderr().await?;
    let filtered = sync_command(&source, &source.connection_string, &target)
        .args(["--tables", &selected_leaf, "--where", "payload <> 999"])
        .output()
        .await?;
    assert!(
        filtered.status.success(),
        "{}",
        String::from_utf8_lossy(&filtered.stderr)
    );
    let log = target.stderr().await?;
    let deletes: Vec<_> = log[before.len()..]
        .lines()
        .filter(|line| line.contains("DELETE FROM"))
        .collect();
    assert_eq!(deletes.len(), 1, "{deletes:?}");
    assert!(
        deletes[0].contains(r#"DELETE FROM "public"."events" WHERE"#),
        "{deletes:?}"
    );
    assert_eq!(
        dst.client()
            .execute("DELETE FROM events WHERE payload = 999", &[])
            .await?,
        1
    );
    assert_eq!(placements(dst.client()).await?, expected_partial);

    let expected: Vec<_> = target_rows
        .into_iter()
        .map(|(label, leaf, _)| (label, leaf, 42))
        .collect();
    let logged_source_url = format!(
        "{}?options=-c%20log_statement%3Dall",
        source.connection_string
    );
    for options in [&[][..], &["--target-truncate"][..]] {
        dst.client()
            .batch_execute("UPDATE events SET payload = -1")
            .await?;
        let source_before = source.stderr().await?;
        let target_before = target.stderr().await?;
        let refreshed = sync_command(&source, &logged_source_url, &target)
            .args(["--tables", "public.events"])
            .args(options)
            .output()
            .await?;
        assert!(
            refreshed.status.success(),
            "{}",
            String::from_utf8_lossy(&refreshed.stderr)
        );
        assert_eq!(placements(dst.client()).await?, expected);

        let source_log = source.stderr().await?;
        let reads: Vec<_> = source_log[source_before.len()..]
            .lines()
            .filter(|line| line.contains("statement: COPY "))
            .collect();
        assert_eq!(reads.len(), 2, "{reads:?}");
        for leaf in ["events_0", "events_1"] {
            let from_leaf = format!(r#"FROM ONLY "public"."{leaf}""#);
            assert_eq!(
                reads
                    .iter()
                    .filter(|line| line.contains(&from_leaf))
                    .count(),
                1,
                "{reads:?}"
            );
        }

        let target_log = target.stderr().await?;
        let statements = &target_log[target_before.len()..];
        let copies: Vec<_> = statements
            .lines()
            .filter(|line| line.contains("statement: COPY "))
            .collect();
        assert_eq!(copies.len(), 2, "{copies:?}");
        assert!(
            copies
                .iter()
                .all(|line| line.contains(r#"COPY "public"."events" "#)),
            "{copies:?}"
        );
        let cleanup = if options.is_empty() {
            r#"DELETE FROM "public"."events""#
        } else {
            r#"TRUNCATE "public"."events""#
        };
        assert_eq!(statements.matches(cleanup).count(), 1, "{statements}");
    }

    Ok(())
}

#[tokio::test]
async fn sync_copies_selected_integer_hash_leaf_directly() -> Result<()> {
    let (source, mut target) =
        tokio::try_join!(PostgresTestDatabase::start(), PostgresTestDatabase::start())?;
    let src = source.connector().await?.connect().await?;
    let dst = target.connector().await?.connect().await?;
    let schema = "
        CREATE TABLE events (id int) PARTITION BY HASH (id);
        CREATE TABLE events_0 PARTITION OF events FOR VALUES WITH (MODULUS 2, REMAINDER 0);
        CREATE TABLE events_1 PARTITION OF events FOR VALUES WITH (MODULUS 2, REMAINDER 1);";
    src.client().batch_execute(schema).await?;
    dst.client().batch_execute(schema).await?;
    src.client()
        .batch_execute("INSERT INTO events SELECT generate_series(1, 100)")
        .await?;
    let expected = src
        .client()
        .query_one("SELECT ARRAY(SELECT id FROM events_0 ORDER BY id)", &[])
        .await?
        .get::<Vec<i32>, _>(0);
    assert!(!expected.is_empty() && expected.len() < 100);

    target
        .connection_string
        .push_str("?options=-c%20log_statement%3Dall");
    let output = sync_command(&source, &source.connection_string, &target)
        .args(["--tables", "public.events_0"])
        .output()
        .await?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let copied = dst
        .client()
        .query_one("SELECT ARRAY(SELECT id FROM events ORDER BY id)", &[])
        .await?
        .get::<Vec<i32>, _>(0);
    assert_eq!(copied, expected);
    let log = target.stderr().await?;
    let copies: Vec<_> = log
        .lines()
        .filter(|line| line.contains("statement: COPY "))
        .collect();
    assert_eq!(copies.len(), 1, "{log}");
    assert!(
        copies[0].contains(r#"statement: COPY "public"."events_0" "#),
        "{copies:?}"
    );
    Ok(())
}

#[tokio::test]
async fn sync_deletes_once_at_integer_hash_root_when_multiple_leaves_are_selected() -> Result<()> {
    let (source, mut target) =
        tokio::try_join!(PostgresTestDatabase::start(), PostgresTestDatabase::start())?;
    let src = source.connector().await?.connect().await?;
    let dst = target.connector().await?.connect().await?;
    let schema = "
        CREATE TABLE events (id int, payload int) PARTITION BY HASH (id);
        CREATE TABLE events_0 PARTITION OF events FOR VALUES WITH (MODULUS 2, REMAINDER 0);
        CREATE TABLE events_1 PARTITION OF events FOR VALUES WITH (MODULUS 2, REMAINDER 1);
        CREATE TABLE otherwise_selected (id int);";
    src.client().batch_execute(schema).await?;
    dst.client().batch_execute(schema).await?;
    src.client()
        .batch_execute("INSERT INTO events VALUES (1, 10), (2, 20), (3, 30)")
        .await?;
    dst.client()
        .batch_execute("INSERT INTO events VALUES (1, -10), (2, -20), (9, -90)")
        .await?;
    target
        .connection_string
        .push_str("?options=-c%20log_statement%3Dall");

    let logged_source_url = format!(
        "{}?options=-c%20log_statement%3Dall",
        source.connection_string
    );
    let result = sync_command(&source, &logged_source_url, &target)
        .args([
            "--tables",
            "public.events_0,public.events_1",
            "--where",
            "id <= 2",
        ])
        .output()
        .await?;
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let row = dst
        .client()
        .query_one("SELECT ARRAY(SELECT payload FROM events ORDER BY id)", &[])
        .await?;
    assert_eq!(row.get::<Vec<i32>, _>(0), [10, 20, -90]);
    let log = target.stderr().await?;
    assert_eq!(
        log.matches(r#"DELETE FROM "public"."events" WHERE"#)
            .count(),
        1,
        "{log}"
    );

    let source_log = source.stderr().await?;
    let hash_query = "SELECT partrelid FROM pg_catalog.pg_partitioned_table WHERE partstrat = 'h'";
    let query_line = source_log
        .lines()
        .find(|line| line.contains(hash_query))
        .context("Expected hash lookup in the source log")?;
    let (_, pid) = query_line
        .split_once('[')
        .context("Expected a backend PID")?;
    let (pid, _) = pid.split_once(']').context("Expected end of backend PID")?;
    let pid = format!("[{pid}]");
    let planner_log: Vec<_> = source_log
        .lines()
        .filter(|line| line.contains(&pid))
        .collect();
    let transaction_start = planner_log
        .iter()
        .position(|line| line.contains("statement: BEGIN"))
        .context("Expected the planner to start its transaction")?;
    let hash_lookup = planner_log
        .iter()
        .position(|line| line.contains(hash_query))
        .context("Expected hash lookup on the planner connection")?;
    let snapshot_export = planner_log
        .iter()
        .position(|line| line.contains("SELECT pg_catalog.pg_export_snapshot()"))
        .context("Expected snapshot export on the planner connection")?;
    assert!(
        transaction_start < hash_lookup && hash_lookup < snapshot_export,
        "{planner_log:#?}"
    );
    assert!(
        planner_log[transaction_start + 1..hash_lookup]
            .iter()
            .any(|line| line.contains("LOCK TABLE public.events")),
        "{planner_log:#?}"
    );
    assert!(
        !planner_log[transaction_start + 1..snapshot_export]
            .iter()
            .any(|line| {
                [
                    "statement: BEGIN",
                    "statement: COMMIT",
                    "statement: ROLLBACK",
                ]
                .iter()
                .any(|stmt| line.contains(stmt))
            }),
        "{planner_log:#?}"
    );
    Ok(())
}
