use pgex::connection::Row;
use std::path::Path;

use anyhow::Result;
use tokio::process::Command;

use super::{postgres::PostgresTestDatabase, program::pgex_binary};

#[tokio::test]
async fn cli_displays_help_without_connection_settings() -> Result<()> {
    for (arguments, expected_code) in [(&[][..], 2), (&["-h"][..], 0), (&["--help"][..], 0)] {
        let output = Command::new(pgex_binary()).args(arguments).output().await?;
        assert_eq!(output.status.code(), Some(expected_code), "{arguments:?}");
        let (help, other) = if expected_code == 0 {
            (&output.stdout, &output.stderr)
        } else {
            (&output.stderr, &output.stdout)
        };
        assert!(other.is_empty(), "{arguments:?}: {other:?}");
        let help = String::from_utf8_lossy(help);
        for expected in [
            "Usage: pgex",
            "--config",
            "--source",
            "--target",
            "Examples:",
            "pgex --config pgex.yml",
            "PGEX_SOURCE_PASSWORD",
            "PGEX_TARGET_PASSWORD",
            "Selection:",
            "Source:",
            "Destination:",
            "Run pgex --help to see all options.",
        ] {
            assert!(help.contains(expected), "Missing {expected:?}: {help}");
        }
        assert!(!help.contains("Missing source.connection.url"), "{help}");
        for line in help.lines() {
            assert!(line.len() <= 80, "Help exceeds 80 columns: {line}");
        }
        if arguments == ["--help"] {
            for expected in [
                "Transfers:",
                "Snapshot:",
                "Timeouts:",
                "--source <URL>\n",
                "--target <URL>\n",
                "--source-exporter-transaction-timeout-ms <MS>\n",
                "--target-truncate",
            ] {
                assert!(help.contains(expected), "Missing {expected:?}: {help}");
            }
        } else {
            assert!(help.lines().count() <= 35, "Brief help is too long: {help}");
            assert!(!help.contains("--source-exporter-transaction-timeout-ms"));
            assert!(!help.contains("--target-truncate"));
        }
    }
    Ok(())
}

#[tokio::test]
async fn cli_and_yaml_users_take_precedence_on_each_connection() -> Result<()> {
    let (source, target) =
        tokio::try_join!(PostgresTestDatabase::start(), PostgresTestDatabase::start())?;
    let source_session = source.connector().await?.connect().await?;
    let target_session = target.connector().await?.connect().await?;
    let schema = "CREATE TABLE public.events (id integer PRIMARY KEY)";
    source_session.client().batch_execute(schema).await?;
    target_session.client().batch_execute(schema).await?;
    source_session
        .client()
        .execute("INSERT INTO public.events VALUES (0)", &[])
        .await?;

    #[derive(Clone, Copy, Debug)]
    enum Username {
        Url,
        Yaml,
        Cli,
    }

    let config = tempfile::NamedTempFile::new()?;
    let connection = |database: &PostgresTestDatabase, username| {
        let url = &database.connection_string;
        let missing_user_url = || url.replacen("pgex_test@", "missing_url_user@", 1);
        match username {
            Username::Url => format!("    url: '{url}'\n"),
            Username::Yaml => format!("    url: '{}'\n    user: pgex_test\n", missing_user_url()),
            Username::Cli => format!(
                "    url: '{}'\n    user: missing_yaml_user\n",
                missing_user_url()
            ),
        }
    };

    for (id, source_user, target_user) in [
        (1, Username::Yaml, Username::Url),
        (2, Username::Url, Username::Yaml),
        (3, Username::Cli, Username::Url),
        (4, Username::Url, Username::Cli),
    ] {
        source_session
            .client()
            .execute("UPDATE public.events SET id = $1", &[&id])
            .await?;
        std::fs::write(
            config.path(),
            format!(
                "source:\n  connection:\n{}  selection:\n    tables: [public.events]\ntarget:\n  connection:\n{}",
                connection(&source, source_user),
                connection(&target, target_user),
            ),
        )?;

        let mut command = config_command(config.path(), &source, &target);
        command
            .env("PGEX_SOURCE_PASSWORD", &source.password)
            .env("PGEX_TARGET_PASSWORD", &target.password);
        if matches!(source_user, Username::Cli) {
            command.args(["--source-user", "pgex_test"]);
        }
        if matches!(target_user, Username::Cli) {
            command.args(["--target-user", "pgex_test"]);
        }
        let output = command.output().await?;
        assert!(
            output.status.success(),
            "source username from {source_user:?}, target username from {target_user:?}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let row = target_session
            .client()
            .query_one("SELECT id FROM public.events", &[])
            .await?;
        assert_eq!(row.get::<i32, _>(0), id);
    }

    source_session.close().await;
    target_session.close().await;
    Ok(())
}

#[tokio::test]
async fn password_precedence_applies_independently_to_source_and_target() -> Result<()> {
    let (source, target) =
        tokio::try_join!(PostgresTestDatabase::start(), PostgresTestDatabase::start())?;
    let source_session = source.connector().await?.connect().await?;
    let target_session = target.connector().await?.connect().await?;
    let schema = "CREATE TABLE public.events (id integer PRIMARY KEY)";
    source_session.client().batch_execute(schema).await?;
    target_session.client().batch_execute(schema).await?;
    source_session
        .client()
        .execute("INSERT INTO public.events VALUES (0)", &[])
        .await?;

    #[derive(Clone, Copy, Debug)]
    enum Password {
        Cli,
        Yaml,
        Environment,
        Url,
    }

    let connection = |database: &PostgresTestDatabase, password| {
        let url_password = match password {
            Password::Url => database.password.as_str(),
            _ => "invalid_url_password",
        };
        let url = database.connection_string.replacen(
            "pgex_test@",
            &format!("pgex_test:{url_password}@"),
            1,
        );
        let yaml_password = match password {
            Password::Cli => "    password: 'invalid_yaml_password'\n".to_owned(),
            Password::Yaml => format!("    password: '{}'\n", database.password),
            Password::Environment | Password::Url => String::new(),
        };
        format!("    url: '{url}'\n{yaml_password}")
    };

    let set_password =
        |command: &mut Command, password, valid: &str, flag: &str, variable: &str| match password {
            Password::Cli => {
                command
                    .args([flag, valid])
                    .env(variable, "invalid_environment_password");
            }
            Password::Yaml => {
                command.env(variable, "invalid_environment_password");
            }
            Password::Environment => {
                command.env(variable, valid);
            }
            Password::Url => {
                command.env_remove(variable);
            }
        };

    let config = tempfile::NamedTempFile::new()?;
    for (id, source_password, target_password) in [
        (1, Password::Cli, Password::Yaml),
        (2, Password::Yaml, Password::Environment),
        (3, Password::Environment, Password::Url),
        (4, Password::Url, Password::Cli),
    ] {
        source_session
            .client()
            .execute("UPDATE public.events SET id = $1", &[&id])
            .await?;
        std::fs::write(
            config.path(),
            format!(
                "source:\n  connection:\n{}  selection:\n    tables: [public.events]\ntarget:\n  connection:\n{}",
                connection(&source, source_password),
                connection(&target, target_password),
            ),
        )?;

        let mut command = config_command(config.path(), &source, &target);
        set_password(
            &mut command,
            source_password,
            &source.password,
            "--source-password",
            "PGEX_SOURCE_PASSWORD",
        );
        set_password(
            &mut command,
            target_password,
            &target.password,
            "--target-password",
            "PGEX_TARGET_PASSWORD",
        );
        let output = command.output().await?;
        assert!(
            output.status.success(),
            "source password from {source_password:?}, target password from {target_password:?}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let row = target_session
            .client()
            .query_one("SELECT id FROM public.events", &[])
            .await?;
        assert_eq!(row.get::<i32, _>(0), id);
    }

    source_session.close().await;
    target_session.close().await;
    Ok(())
}

fn config_command(
    path: &Path,
    source: &PostgresTestDatabase,
    target: &PostgresTestDatabase,
) -> Command {
    let mut command = Command::new(pgex_binary());
    command
        .arg("--config")
        .arg(path)
        .arg("--ca")
        .arg(source.ca.path())
        .arg("--target-ca")
        .arg(target.ca.path());
    command
}

#[tokio::test]
async fn cli_uses_destination_enum_during_copy() -> Result<()> {
    let source = PostgresTestDatabase::start().await?;
    let target = PostgresTestDatabase::start().await?;
    let source_session = source.connector().await?.connect().await?;
    let target_session = target.connector().await?.connect().await?;
    let table = "CREATE TABLE public.events (first public.priority, second public.priority);";
    source_session
        .client()
        .batch_execute(&format!(
            "CREATE TYPE public.priority AS ENUM ('low', 'high');
             {table}
             INSERT INTO public.events VALUES ('low', 'high');"
        ))
        .await?;
    target_session
        .client()
        .batch_execute(&format!(
            "CREATE TYPE public.priority AS ENUM ('high', 'low'); {table}"
        ))
        .await?;
    let source_url = format!(
        "{}?options=-c%20log_statement%3Dall",
        source.connection_string
    );

    let run = || {
        let mut command = Command::new(pgex_binary());
        command
            .arg("--source")
            .arg(&source_url)
            .arg("--ca")
            .arg(source.ca.path())
            .env("PGEX_SOURCE_PASSWORD", &source.password)
            .arg("--target")
            .arg(&target.connection_string)
            .arg("--target-ca")
            .arg(target.ca.path())
            .env("PGEX_TARGET_PASSWORD", &target.password)
            .args(["--tables", "public.events"]);
        command
    };

    let copied = run().output().await?;
    assert!(
        copied.status.success(),
        "{}",
        String::from_utf8_lossy(&copied.stderr)
    );
    assert_eq!(copied.stdout, b"Sync complete.\n");
    let source_log = source.stderr().await?;
    assert!(
        !source_log.contains("statement: EXECUTE dumpEnumType("),
        "{source_log}"
    );
    let row = target_session
        .client()
        .query_one(
            "SELECT first::text, second::text, first < second FROM public.events",
            &[],
        )
        .await?;
    assert_eq!(row.get::<String, _>(0), "low");
    assert_eq!(row.get::<String, _>(1), "high");
    assert!(!row.get::<bool, _>(2));

    target_session
        .client()
        .batch_execute("ALTER TYPE public.priority RENAME VALUE 'high' TO 'unavailable';")
        .await?;
    let mismatch = run().output().await?;
    assert!(!mismatch.status.success());
    let error = String::from_utf8_lossy(&mismatch.stderr);
    assert!(
        error.contains(r#"invalid input value for enum priority: "high""#)
            || error.contains(r#"invalid input value for enum public.priority: "high""#),
        "{error}",
    );

    let row = target_session
        .client()
        .query_one("SELECT first::text, second::text FROM public.events", &[])
        .await?;
    assert_eq!(row.get::<String, _>(0), "low");
    assert_eq!(row.get::<String, _>(1), "unavailable");

    target_session
        .client()
        .batch_execute("DROP TABLE public.events")
        .await?;
    let missing = run().output().await?;
    assert!(!missing.status.success());
    let error = String::from_utf8_lossy(&missing.stderr);
    assert!(
        error.contains("Run with destination tables locked"),
        "{error}"
    );
    assert!(
        error.contains(r#"Table "public"."events" does not exist"#),
        "{error}"
    );
    source_session.close().await;
    target_session.close().await;
    Ok(())
}

#[tokio::test]
async fn cli_rejects_a_missing_destination() -> Result<()> {
    let output = Command::new(pgex_binary())
        .args(["--source", "dbname=source"])
        .output()
        .await?;

    assert!(!output.status.success());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("target.connection.url"), "{error}");
    Ok(())
}

#[tokio::test]
async fn cli_reports_when_a_selected_relation_has_no_table_layout() -> Result<()> {
    let database = PostgresTestDatabase::start().await?;
    let session = database.connector().await?.connect().await?;
    session
        .client()
        .batch_execute("CREATE VIEW public.events_view AS SELECT 1 AS id")
        .await?;
    session.close().await;

    let output = Command::new(pgex_binary())
        .arg("--source")
        .arg(&database.connection_string)
        .arg("--ca")
        .arg(database.ca.path())
        .env("PGEX_SOURCE_PASSWORD", &database.password)
        .args(["--target", "dbname=target"])
        .args(["--tables", "public.events_view"])
        .output()
        .await?;

    assert!(!output.status.success());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        error.contains(
            r#"Selected source relation "public"."events_view" is not a plain or partitioned table"#
        ),
        "{error}"
    );
    Ok(())
}

#[tokio::test]
async fn cli_names_the_supplied_table_when_its_schema_is_missing() -> Result<()> {
    let database = PostgresTestDatabase::start().await?;
    let output = Command::new(pgex_binary())
        .arg("--source")
        .arg(&database.connection_string)
        .arg("--ca")
        .arg(database.ca.path())
        .env("PGEX_SOURCE_PASSWORD", &database.password)
        .args(["--target", "dbname=target"])
        .args(["--tables", "missing_schema.events,public.missing_table"])
        .output()
        .await?;

    assert!(!output.status.success());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        error.contains("No table layout found for missing_schema.events"),
        "{error}"
    );
    Ok(())
}

#[tokio::test]
async fn omitted_table_list_locks_discovered_tables_but_explicit_list_only_locks_selected_tables()
-> Result<()> {
    let (source, mut target) =
        tokio::try_join!(PostgresTestDatabase::start(), PostgresTestDatabase::start())?;
    let blocker = source.connector().await?.connect().await?;
    let destination = target.connector().await?.connect().await?;
    let schema = "CREATE SCHEMA audit;
                  CREATE TABLE audit.documents (company_id bigint);
                  CREATE TABLE public.events (company_id bigint)";
    for (session, value) in [(&blocker, 1), (&destination, -1)] {
        session.client().batch_execute(schema).await?;
        session
            .client()
            .batch_execute(&format!(
                "INSERT INTO audit.documents VALUES ({value});
                 INSERT INTO public.events VALUES ({value})"
            ))
            .await?;
    }
    blocker
        .client()
        .batch_execute("BEGIN; LOCK TABLE audit.documents IN ACCESS EXCLUSIVE MODE")
        .await?;

    let config = tempfile::NamedTempFile::new()?;
    tokio::fs::write(config.path(), "source:\n  lock_wait_timeout_ms: 1000\n").await?;
    target
        .connection_string
        .push_str("?options=-c%20log_statement%3Dall");
    let run = || {
        let mut command = Command::new(pgex_binary());
        command
            .kill_on_drop(true)
            .arg("--source")
            .arg(&source.connection_string)
            .arg("--ca")
            .arg(source.ca.path())
            .env("PGEX_SOURCE_PASSWORD", &source.password)
            .arg("--target")
            .arg(&target.connection_string)
            .arg("--target-ca")
            .arg(target.ca.path())
            .env("PGEX_TARGET_PASSWORD", &target.password);
        command
    };

    let deadline = std::time::Duration::from_secs(10);
    let blocked_cli = tokio::time::timeout(
        deadline,
        run()
            .args(["--source-lock-wait-timeout-ms", "1000"])
            .output(),
    )
    .await??;
    let blocked_yaml =
        tokio::time::timeout(deadline, run().arg("--config").arg(config.path()).output()).await??;
    for blocked in [blocked_cli, blocked_yaml] {
        assert!(!blocked.status.success());
        let error = String::from_utf8_lossy(&blocked.stderr);
        assert!(error.contains("due to lock timeout"), "{error}");
        assert!(
            error.contains("Query was: LOCK TABLE audit.documents"),
            "{error}"
        );
    }
    let log = target.stderr().await?;
    assert!(
        !["DELETE FROM", "TRUNCATE ", "COPY "]
            .iter()
            .any(|statement| log.contains(statement)),
        "{log}"
    );
    let read_rows = async || {
        destination
            .client()
            .query_one(
                "SELECT ARRAY(TABLE audit.documents), ARRAY(TABLE public.events)",
                &[],
            )
            .await
    };
    let row = read_rows().await?;
    assert_eq!(row.try_get::<Vec<i64>, _>(0)?, [-1]);
    assert_eq!(row.try_get::<Vec<i64>, _>(1)?, [-1]);

    let explicit = tokio::time::timeout(
        deadline,
        run()
            .args([
                "--tables",
                "public.events",
                "--source-lock-wait-timeout-ms",
                "1000",
            ])
            .output(),
    )
    .await??;
    blocker.client().batch_execute("ROLLBACK").await?;
    blocker.close().await;
    assert!(
        explicit.status.success(),
        "{}",
        String::from_utf8_lossy(&explicit.stderr)
    );
    assert_eq!(explicit.stdout, b"Sync complete.\n");
    let row = read_rows().await?;
    assert_eq!(row.try_get::<Vec<i64>, _>(0)?, [-1]);
    assert_eq!(row.try_get::<Vec<i64>, _>(1)?, [1]);
    Ok(())
}

#[tokio::test]
async fn ambient_pgpassword_does_not_replace_missing_pgex_credentials() -> Result<()> {
    let database = PostgresTestDatabase::start().await?;
    let output = Command::new(pgex_binary())
        .args([
            "--source",
            &database.connection_string,
            "--target",
            &database.connection_string,
        ])
        .arg("--ca")
        .arg(database.ca.path())
        .arg("--target-ca")
        .arg(database.ca.path())
        .args(["--tables", "public.missing"])
        .env_remove("PGEX_SOURCE_PASSWORD")
        .env_remove("PGEX_TARGET_PASSWORD")
        .env("PGPASSWORD", &database.password)
        .output()
        .await?;
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert!(error.contains("no password supplied"), "{error}");
    Ok(())
}
