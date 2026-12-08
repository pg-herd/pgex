use super::{PostgresTestDatabase, sync_command};
use anyhow::{Context, Result};
use pgex::connection::Row;

#[tokio::test]
async fn per_table_filter_example() -> Result<()> {
    let (source, target) =
        tokio::try_join!(PostgresTestDatabase::start(), PostgresTestDatabase::start())?;
    let src = source.connector().await?.connect().await?;
    let dst = target.connector().await?.connect().await?;
    for db in [&src, &dst] {
        db.client()
            .batch_execute(
                "CREATE TABLE orders (id int PRIMARY KEY, status text);
             CREATE TABLE customers (id int PRIMARY KEY, active bool)",
            )
            .await?;
    }
    src.client()
        .batch_execute(
            "INSERT INTO orders VALUES (1,'paid'), (2,'pending');
         INSERT INTO customers VALUES (3,true), (4,false)",
        )
        .await?;
    dst.client()
        .batch_execute(
            "INSERT INTO orders VALUES (11,'paid'), (12,'pending');
         INSERT INTO customers VALUES (13,true), (14,false)",
        )
        .await?;
    let config = tempfile::NamedTempFile::new()?;
    std::fs::write(
        config.path(),
        "copy_rules:
  tables:
    - public.orders: {where: \"status = 'paid'\"}
    - public.customers: {where: 'active'}
",
    )?;
    let output = sync_command(&source, &source.connection_string, &target)
        .arg("--config")
        .arg(config.path())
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
            "SELECT ARRAY(SELECT id FROM orders ORDER BY id),
                ARRAY(SELECT id FROM customers ORDER BY id)",
            &[],
        )
        .await?;
    assert_eq!(row.get::<Vec<i32>, _>(0), [1, 12]);
    assert_eq!(row.get::<Vec<i32>, _>(1), [3, 14]);
    Ok(())
}

#[tokio::test]
async fn applies_a_delete_filter_separately_from_a_copy_predicate() -> Result<()> {
    let (source, target) =
        tokio::try_join!(PostgresTestDatabase::start(), PostgresTestDatabase::start())?;
    let source_session = source.connector().await?.connect().await?;
    let target_session = target.connector().await?.connect().await?;
    let schema = "CREATE TABLE public.items (id integer PRIMARY KEY, label text)";
    source_session.client().batch_execute(schema).await?;
    target_session.client().batch_execute(schema).await?;
    let label = r"O'Reilly\notes";
    source_session
        .client()
        .execute(
            "INSERT INTO public.items VALUES (1, $1), (2, 'excluded')",
            &[&label],
        )
        .await?;
    target_session
        .client()
        .batch_execute("INSERT INTO public.items VALUES (1, 'stale'), (3, 'remove'), (4, 'keep')")
        .await?;
    let config = tempfile::NamedTempFile::new()?;
    std::fs::write(
        config.path(),
        "copy_rules:
  tables:
    - public.items:
        target:
          delete_where: 'id <= {{delete_through:integer}}'
",
    )?;

    let output = sync_command(&source, &source.connection_string, &target)
        .arg("--config")
        .arg(config.path())
        .args([
            "--where",
            "label = {{label}} -- trailing comment",
            "--param",
            &format!("label={label}"),
            "--param",
            "delete_through=3",
        ])
        .output()
        .await?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let rows = target_session
        .client()
        .query("SELECT id, label FROM public.items ORDER BY id", &[])
        .await?;
    let values: Vec<_> = rows
        .iter()
        .map(|row| (row.get::<i32, _>(0), row.get::<&str, _>(1)))
        .collect();
    assert_eq!(values, [(1, label), (4, "keep")]);
    source_session.close().await;
    target_session.close().await;
    Ok(())
}

#[tokio::test]
async fn refreshes_the_entire_table_without_a_filter_or_company_column() -> Result<()> {
    let (source, target) =
        tokio::try_join!(PostgresTestDatabase::start(), PostgresTestDatabase::start())?;
    let source_session = source.connector().await?.connect().await?;
    let target_session = target.connector().await?.connect().await?;
    let schema = "CREATE TABLE public.items (id integer PRIMARY KEY, label text)";
    source_session.client().batch_execute(schema).await?;
    target_session.client().batch_execute(schema).await?;
    source_session
        .client()
        .batch_execute("INSERT INTO public.items VALUES (1, 'first'), (2, 'second')")
        .await?;
    target_session
        .client()
        .batch_execute("INSERT INTO public.items VALUES (1, 'stale'), (3, 'destination only')")
        .await?;

    let output = sync_command(&source, &source.connection_string, &target)
        .args(["--tables", "public.items"])
        .output()
        .await?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let rows = target_session
        .client()
        .query("SELECT id, label FROM public.items ORDER BY id", &[])
        .await?;
    let values: Vec<_> = rows
        .iter()
        .map(|row| (row.get::<i32, _>(0), row.get::<&str, _>(1)))
        .collect();
    assert_eq!(values, [(1, "first"), (2, "second")]);
    source_session.close().await;
    target_session.close().await;
    Ok(())
}

#[tokio::test]
async fn refreshes_filtered_rows_and_rolls_back_the_group_if_copy_fails() -> Result<()> {
    let (source, target) =
        tokio::try_join!(PostgresTestDatabase::start(), PostgresTestDatabase::start())?;
    let source_session = source.connector().await?.connect().await?;
    let target_session = target.connector().await?.connect().await?;
    let schema = r#"
        CREATE TABLE public.a_events (
            company_id integer, payload text, payload_length integer
                GENERATED ALWAYS AS (length(payload)) STORED
        );
        CREATE TABLE public.b_events (LIKE public.a_events INCLUDING GENERATED);
    "#;
    source_session.client().batch_execute(schema).await?;
    target_session.client().batch_execute(schema).await?;
    source_session
        .client()
        .batch_execute(
            "INSERT INTO public.a_events (company_id, payload)
             VALUES (1, repeat('x', 600000)), (2, 'source two'), (3, 'source three');
         INSERT INTO public.b_events (company_id, payload) VALUES (1, 'source one');
         ANALYZE public.a_events;
         ANALYZE public.b_events;",
        )
        .await?;
    target_session
        .client()
        .batch_execute(
            "INSERT INTO public.a_events (company_id, payload)
             VALUES (1, 'old one'), (2, 'old two'), (3, 'keep three');
         INSERT INTO public.b_events (company_id, payload) VALUES (1, 'old one');
         ALTER TABLE public.b_events ADD CHECK (payload <> 'source one');",
        )
        .await?;

    let run = || {
        let mut command = sync_command(&source, &source.connection_string, &target);
        command.args([
            "--where",
            "company_id = ANY({{ids:integer[]}})",
            "--param",
            "ids=1,2",
        ]);
        command
    };
    let read_rows = async || -> Result<Vec<(i32, String, i32)>> {
        let rows = target_session
            .client()
            .query(
                "SELECT company_id, payload, payload_length FROM public.a_events
             UNION ALL
             SELECT company_id + 10, payload, payload_length FROM public.b_events
             ORDER BY 1",
                &[],
            )
            .await?;
        rows.into_iter()
            .map(|row| Ok((row.try_get(0)?, row.try_get(1)?, row.try_get(2)?)))
            .collect()
    };

    let original = read_rows().await?;
    let failed = run().output().await?;
    assert!(!failed.status.success());
    let error = String::from_utf8_lossy(&failed.stderr);
    assert!(
        error.contains("Finish destination COPY") && error.contains("check constraint"),
        "{error}"
    );
    assert_eq!(read_rows().await?, original);

    target_session
        .client()
        .batch_execute("ALTER TABLE public.b_events DROP CONSTRAINT b_events_payload_check")
        .await?;
    let success = run().output().await?;
    assert!(
        success.status.success(),
        "{}",
        String::from_utf8_lossy(&success.stderr)
    );
    assert_eq!(
        read_rows().await?,
        [
            (1, "x".repeat(600000), 600000),
            (2, "source two".into(), 10),
            (3, "keep three".into(), 10),
            (11, "source one".into(), 10),
        ]
    );
    source_session.close().await;
    target_session.close().await;
    Ok(())
}

#[tokio::test]
async fn sync_respects_extension_configuration_filters_and_overrides() -> Result<()> {
    let (source, target) =
        tokio::try_join!(PostgresTestDatabase::start(), PostgresTestDatabase::start())?;
    let src = source.connector().await?.connect().await?;
    let dst = target.connector().await?.connect().await?;
    // Model a table registered by pg_extension_config_dump() in an extension script.
    src.client()
        .batch_execute(
            "
        CREATE TABLE extension_settings (id int PRIMARY KEY);
        ALTER EXTENSION plpgsql ADD TABLE extension_settings;
        UPDATE pg_catalog.pg_extension
        SET extconfig = ARRAY['extension_settings'::regclass::oid],
            extcondition = ARRAY['WHERE id > 0']
        WHERE extname = 'plpgsql';
        INSERT INTO extension_settings VALUES (0), (1), (2);
        CREATE TABLE ordinary (id int);
        INSERT INTO ordinary VALUES (42);",
        )
        .await?;
    dst.client()
        .batch_execute(
            "
        CREATE TABLE extension_settings (id int PRIMARY KEY);
        INSERT INTO extension_settings VALUES (0), (2), (9);
        CREATE TABLE ordinary (id int);",
        )
        .await?;
    let run = async |options: &[&str]| -> Result<String> {
        let result = sync_command(&source, &source.connection_string, &target)
            .args(["--tables", "public.extension_settings"])
            .args(options)
            .output()
            .await?;
        let stderr = String::from_utf8_lossy(&result.stderr);
        assert!(result.status.success(), "{stderr}");
        Ok(stderr.into_owned())
    };
    let rows = async || -> Result<Vec<i32>> {
        Ok(dst
            .client()
            .query_one(
                "SELECT ARRAY(SELECT id FROM extension_settings ORDER BY id)",
                &[],
            )
            .await?
            .try_get(0)?)
    };
    for ignore in [false, true] {
        let output = sync_command(&source, &source.connection_string, &target)
            .args(["--tables", "public.ordinary", "--target-truncate"])
            .arg(format!("--ignore-extension-config-dump-filter={ignore}"))
            .output()
            .await?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(rows().await?, [0, 2, 9]);
        let row = dst
            .client()
            .query_one("SELECT id FROM ordinary", &[])
            .await?;
        assert_eq!(row.try_get::<i32, _>(0)?, 42);
    }
    let skipped = |stderr: &str| stderr.contains(r#"skipping "public"."extension_settings""#);
    for options in [&[][..], &["--where", "id <> 2"][..]] {
        assert!(skipped(&run(options).await?));
        assert_eq!(rows().await?, [0, 2, 9]);
    }

    let config = tempfile::NamedTempFile::new()?;
    let path = config.path().to_str().context("UTF-8 config path")?;
    std::fs::write(
        path,
        "
target:
  delete_filters:
    public.extension_settings: 'id <> 2'
",
    )?;
    assert!(skipped(
        &run(&["--config", path, "--target-truncate"]).await?
    ));
    assert_eq!(rows().await?, [0, 2, 9]);

    run(&["--target-skip-delete", "--where", "id = 1"]).await?;
    assert_eq!(rows().await?, [0, 1, 2, 9]);

    // The user explicitly asked to delete row 0. The extension filter applies to COPY only.
    run(&["--config", path, "--where", "id <> 2"]).await?;
    assert_eq!(rows().await?, [1, 2]);

    dst.client()
        .batch_execute("INSERT INTO extension_settings VALUES (9)")
        .await?;
    run(&["--ignore-extension-config-dump-filter", "--where", "id = 0"]).await?;
    assert_eq!(rows().await?, [0, 1, 2, 9]);

    std::fs::write(
        path,
        "copy_rules: {ignore_extension_config_dump_filter: true}",
    )?;
    run(&["--config", path, "--target-truncate"]).await?;
    assert_eq!(rows().await?, [0, 1, 2]);
    assert!(skipped(
        &run(&[
            "--config",
            path,
            "--ignore-extension-config-dump-filter=false"
        ])
        .await?
    ));
    Ok(())
}
