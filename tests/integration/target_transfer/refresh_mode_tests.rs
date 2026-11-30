use super::{PostgresTestDatabase, sync_command};
use anyhow::{Context, Result};
use pgex::connection::Row;

#[tokio::test]
async fn skip_delete_preserves_destination_rows_and_inserts_selected_rows() -> Result<()> {
    let (source, target) =
        tokio::try_join!(PostgresTestDatabase::start(), PostgresTestDatabase::start())?;
    let source_session = source.connector().await?.connect().await?;
    let target_session = target.connector().await?.connect().await?;
    let schema =
        "CREATE TABLE public.events (company_id integer, id integer, PRIMARY KEY (company_id, id))";
    source_session.client().batch_execute(schema).await?;
    target_session.client().batch_execute(schema).await?;
    source_session
        .client()
        .batch_execute("INSERT INTO public.events VALUES (1, 10), (2, 20)")
        .await?;
    target_session
        .client()
        .batch_execute("INSERT INTO public.events VALUES (1, 11), (2, 21)")
        .await?;

    let mut command = sync_command(&source, &source.connection_string, &target);
    command.args([
        "--tables",
        "public.events",
        "--where",
        "company_id = 1",
        "--target-skip-delete",
    ]);
    let output = command.output().await?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let duplicate = command.output().await?;
    assert!(!duplicate.status.success());
    let error = String::from_utf8_lossy(&duplicate.stderr);
    assert!(error.contains("duplicate key"), "{error}");
    let rows = target_session
        .client()
        .query("SELECT id FROM public.events ORDER BY id", &[])
        .await?;
    let ids: Vec<i32> = rows.iter().map(|row| row.get(0)).collect();
    assert_eq!(ids, [10, 11, 21]);
    Ok(())
}

#[tokio::test]
async fn truncate_and_filtered_copy_commit_or_roll_back_together() -> Result<()> {
    let (source, mut target) =
        tokio::try_join!(PostgresTestDatabase::start(), PostgresTestDatabase::start())?;
    let source_session = source.connector().await?.connect().await?;
    let target_session = target.connector().await?.connect().await?;
    source_session
        .client()
        .batch_execute(
            "CREATE TABLE public.a_first (id integer);
                        INSERT INTO public.a_first VALUES (1);
                        CREATE TABLE public.items (id integer PRIMARY KEY);
                        INSERT INTO public.items VALUES (1), (2)",
        )
        .await?;
    let target_client = target_session.client();
    target_client
        .batch_execute(
            "CREATE TABLE public.a_first (id integer);
                        INSERT INTO public.a_first VALUES (9);
                        CREATE TABLE public.items (id integer PRIMARY KEY);
                        CREATE TABLE public.children (item_id integer REFERENCES public.items);
                        INSERT INTO public.items VALUES (9);
                        INSERT INTO public.children VALUES (9)",
        )
        .await?;

    target
        .connection_string
        .push_str("?options=-c%20log_statement%3Dall");
    let run = || {
        let mut command = sync_command(&source, &source.connection_string, &target);
        command.args([
            "--tables",
            "public.a_first,public.items",
            "--where",
            "id = 1",
            "--target-truncate",
        ]);
        command
    };
    let result = run().output().await?;
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let row = target_client
        .query_one(
            "SELECT ARRAY(SELECT id FROM public.items), (SELECT count(*) FROM public.children),
                    ARRAY(SELECT id FROM public.a_first)",
            &[],
        )
        .await?;
    assert_eq!(row.get::<Vec<i32>, _>(0), [1]);
    assert_eq!(row.get::<i64, _>(1), 0);
    assert_eq!(row.get::<Vec<i32>, _>(2), [1]);
    let log = target.stderr().await?;
    let truncate = log
        .find(r#"statement: TRUNCATE "public"."items" CASCADE"#)
        .context("Expected simple-query TRUNCATE")?;
    assert!(
        log[truncate..].contains(r#"statement: COPY "public"."items""#),
        "{log}"
    );

    target_client
        .batch_execute(
            "UPDATE public.a_first SET id = 9;
                        UPDATE public.items SET id = 9;
                        INSERT INTO public.children VALUES (9);
                        ALTER TABLE public.items ADD CHECK (id > 8)",
        )
        .await?;
    for replica_role in [false, true] {
        let mut command = run();
        if replica_role {
            command.arg("--target-replica-role");
        }
        let result = command.output().await?;
        assert!(!result.status.success());
        let error = String::from_utf8_lossy(&result.stderr);
        assert!(error.contains("violates check constraint"), "{error}");
        let remaining = target_client
            .query_one(
                "SELECT ARRAY(SELECT id FROM public.items),
                        ARRAY(SELECT item_id FROM public.children),
                        ARRAY(SELECT id FROM public.a_first)",
                &[],
            )
            .await?;
        assert_eq!(remaining.get::<Vec<i32>, _>(0), [9]);
        assert_eq!(remaining.get::<Vec<i32>, _>(1), [9]);
        assert_eq!(remaining.get::<Vec<i32>, _>(2), [9]);
        if replica_role {
            let log = target.stderr().await?;
            let set_role = "statement: SET LOCAL session_replication_role = replica";
            let (_, grouped_refresh) = log.split_once(set_role).context("Expected replica role")?;
            assert!(!grouped_refresh.contains(set_role), "{grouped_refresh}");
            for table in ["a_first", "items"] {
                let truncate = format!(r#"statement: TRUNCATE "public"."{table}" CASCADE"#);
                assert!(grouped_refresh.contains(&truncate), "{grouped_refresh}");
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn syncs_quoted_catalog_names_with_literal_filters_and_truncate() -> Result<()> {
    let (source, target) =
        tokio::try_join!(PostgresTestDatabase::start(), PostgresTestDatabase::start())?;
    let source_session = source.connector().await?.connect().await?;
    let target_session = target.connector().await?.connect().await?;
    let schema = r#"CREATE SCHEMA "odd ""雪";
        CREATE TABLE "odd ""雪"."Mixed ' table" ("i""d" integer PRIMARY KEY, "la""bel" text)"#;
    source_session.client().batch_execute(schema).await?;
    target_session.client().batch_execute(schema).await?;
    let label = "O'Reilly\\notes 雪'; DROP TABLE nope; --";
    source_session
        .client()
        .execute(
            r#"INSERT INTO "odd ""雪"."Mixed ' table" VALUES (1, $1), (2, 'excluded')"#,
            &[&label],
        )
        .await?;
    for truncate in [false, true] {
        target_session.client().execute(
            r#"INSERT INTO "odd ""雪"."Mixed ' table" VALUES (1, $1) ON CONFLICT ("i""d") DO UPDATE SET "la""bel" = excluded."la""bel""#,
            &[&label],
        ).await?;
        let mut command = sync_command(&source, &source.connection_string, &target);
        command.args([
            "--where",
            r#""la""bel" = {{label:text}}"#,
            "--param",
            &format!("label={label}"),
        ]);
        // Ambient libpq identity variables must not change explicit credentials.
        command
            .env("PGUSER", "ambient_user_must_be_ignored")
            .env("PGDATABASE", "ambient_db_must_be_ignored");
        if truncate {
            command.arg("--target-truncate");
        }
        let output = command.output().await?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let rows = target_session
            .client()
            .query(
                r#"SELECT "i""d", "la""bel" FROM "odd ""雪"."Mixed ' table""#,
                &[],
            )
            .await?;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].get::<i32, _>(0), 1);
        assert_eq!(rows[0].get::<String, _>(1), label);
    }
    source_session.close().await;
    target_session.close().await;
    Ok(())
}
