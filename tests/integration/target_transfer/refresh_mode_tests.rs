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
async fn truncates_the_complete_selection_once_before_copy() -> Result<()> {
    let (source, mut target) =
        tokio::try_join!(PostgresTestDatabase::start(), PostgresTestDatabase::start())?;
    let source_session = source.connector().await?.connect().await?;
    let target_session = target.connector().await?.connect().await?;
    let schema = "CREATE TABLE public.a_first (id integer);
                  CREATE TABLE public.items (id integer PRIMARY KEY);
                  CREATE TABLE public.children (id integer REFERENCES public.items)";
    let src = source_session.client();
    let dst = target_session.client();
    for (db, value) in [(src, 1), (dst, 9)] {
        db.batch_execute(schema).await?;
        db.batch_execute(&format!(
            "INSERT INTO public.a_first VALUES ({value});
             INSERT INTO public.items VALUES ({value});
             INSERT INTO public.children VALUES ({value})",
        ))
        .await?;
    }

    target
        .connection_string
        .push_str("?options=-c%20log_statement%3Dall");
    let run = |tables| {
        let mut command = sync_command(&source, &source.connection_string, &target);
        command.args([
            "--tables",
            tables,
            "--target-truncate",
            "--target-replica-role",
        ]);
        command
    };
    let read_rows = async || {
        dst.query_one(
            "SELECT ARRAY(TABLE public.a_first), ARRAY(TABLE public.items), ARRAY(TABLE public.children)",
            &[],
        )
        .await
    };

    let failed = run("public.a_first,public.items").output().await?;
    let error = String::from_utf8_lossy(&failed.stderr);
    assert!(!failed.status.success(), "{error}");
    assert!(
        error.contains("cannot truncate a table referenced in a foreign key constraint"),
        "{error}"
    );
    let row = read_rows().await?;
    for column in 0..3 {
        assert_eq!(row.get::<Vec<i32>, _>(column), [9]);
    }
    let before = target.stderr().await?;
    assert!(!before.contains("statement: COPY "), "{before}");

    let result = run("public.a_first,public.children,public.items")
        .output()
        .await?;
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let row = read_rows().await?;
    for column in 0..3 {
        assert_eq!(row.get::<Vec<i32>, _>(column), [1]);
    }
    let log = target.stderr().await?;
    let refresh = log
        .strip_prefix(&before)
        .context("Expected the earlier destination log")?;
    assert_eq!(
        refresh.matches("statement: TRUNCATE ").count(),
        1,
        "{refresh}"
    );
    let truncate = refresh
        .find(r#"statement: TRUNCATE "public"."a_first", "public"."children", "public"."items""#)
        .context("Expected one TRUNCATE naming all selected tables")?;
    let copy = refresh
        .find("statement: COPY ")
        .context("Expected COPY after TRUNCATE")?;
    assert!(truncate < copy, "{refresh}");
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
