use std::{io::Write, path::Path};

use anyhow::Result;
use pgex::connection::Row;
use tokio::process::Command;

use super::{postgres::PostgresTestDatabase, program::pgex_binary};

#[tokio::test]
async fn copies_the_rows_selected_by_the_yaml_examples() -> Result<()> {
    let (source, target) =
        tokio::try_join!(PostgresTestDatabase::start(), PostgresTestDatabase::start())?;
    let source_session = source.connector().await?.connect().await?;
    let target_session = target.connector().await?.connect().await?;
    for session in [&source_session, &target_session] {
        session
            .client()
            .batch_execute(
                "CREATE TABLE orders (id int PRIMARY KEY, tenant_id bigint, status text);
             CREATE TABLE customers (id int PRIMARY KEY, tenant_id bigint, active boolean);
             CREATE TABLE products (id int PRIMARY KEY, tenant_id bigint, updated_at date);
             CREATE TABLE inventory (id int PRIMARY KEY, updated_at date);",
            )
            .await?;
    }
    source_session
        .client()
        .batch_execute(
            "INSERT INTO orders VALUES (1, 42, 'paid'), (2, 42, 'pending'), (3, 99, 'paid');
         INSERT INTO customers VALUES (4, 42, true), (5, 42, false), (6, 99, true);
         INSERT INTO products VALUES (7, 42, '2025-12-31'), (8, 99, '2026-01-01');
         INSERT INTO inventory VALUES (9, '2026-01-01'), (13, '2025-12-31');",
        )
        .await?;

    let examples = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples");
    let full = examples.join("pgex.yml");
    let all = examples.join("all-tables.yml");
    let (_, yaml_docs) = include_str!("../../README.md")
        .split_once("### YAML configuration")
        .unwrap();
    let (_, block) = yaml_docs.split_once("```yaml\n").unwrap();
    let (yaml, _) = block.split_once("\n```").unwrap();
    let mut readme = tempfile::NamedTempFile::new()?;
    readme.write_all(yaml.as_bytes())?;
    for (file, selected, schema_change, expected) in [
        // Explicit DELETE for orders removes the stale pending order (10).
        // Customers inherit their source filter for DELETE, preserving inactive 11.
        // Products uses tenant_id and copies old product 7. Inventory uses the
        // shared date cutoff and preserves old destination row 12.
        (full.as_path(), None, None, ["1", "4,11,15", "7", "9,12"]),
        (readme.path(), None, None, ["1", "4,11,15", "7", "9,12"]),
        // A CLI subset keeps its YAML rules and leaves the other destination tables intact.
        (
            &full,
            Some("public.products"),
            None,
            ["10", "11,15", "7", "12,14"],
        ),
        (
            &full,
            Some("public.orders,public.customers"),
            None,
            ["1", "4,11,15", "16", "12,14"],
        ),
        // Discover all four tables. Only orders has a filter in this example.
        (&all, None, None, ["1,3,10", "4,5,6", "7,8", "9,13"]),
        // Without active, the tenant rule copies both customers for tenant 42
        // and removes stale customer 11 through the default destination DELETE.
        (
            &full,
            None,
            Some("ALTER TABLE customers RENAME COLUMN active TO enabled"),
            ["1", "4,5,15", "7", "9,12"],
        ),
        // The discover-all example has no fallback row condition for orders.
        (
            &all,
            None,
            Some("ALTER TABLE orders RENAME COLUMN status TO state"),
            ["1,2,3", "4,5,6", "7,8", "9,13"],
        ),
        // Back on the explicit list, orders now uses the tenant rule for COPY.
        (&full, None, None, ["1,2", "4,5,15", "7", "9,12"]),
    ] {
        if let Some(sql) = schema_change {
            source_session.client().batch_execute(sql).await?;
            target_session.client().batch_execute(sql).await?;
        }
        target_session
            .client()
            .batch_execute(
                "TRUNCATE orders, customers, products, inventory;
             INSERT INTO orders VALUES (10, 42, 'pending');
             INSERT INTO customers VALUES (11, 42, false), (15, 99, true);
             INSERT INTO products VALUES (16, 42, '2025-01-01');
             INSERT INTO inventory VALUES (12, '2025-12-31'), (14, '2026-01-02');",
            )
            .await?;
        let mut command = Command::new(pgex_binary());
        if let Some(tables) = selected {
            command.args(["--tables", tables]);
        }
        let output = command
            .arg("--config")
            .arg(file)
            .args([
                "--source",
                &source.connection_string,
                "--source-user",
                "pgex_test",
            ])
            .arg("--ca")
            .arg(source.ca.path())
            .env("PGEX_SOURCE_PASSWORD", &source.password)
            .args([
                "--target",
                &target.connection_string,
                "--target-user",
                "pgex_test",
            ])
            .arg("--target-ca")
            .arg(target.ca.path())
            .env("PGEX_TARGET_PASSWORD", &target.password)
            .output()
            .await?;
        assert!(
            output.status.success(),
            "{}: {}",
            file.display(),
            String::from_utf8_lossy(&output.stderr)
        );
        for (table, ids) in ["orders", "customers", "products", "inventory"]
            .into_iter()
            .zip(expected)
        {
            let query = format!("SELECT string_agg(id::text, ',' ORDER BY id) FROM {table}");
            let row = target_session.client().query_one(&query, &[]).await?;
            assert_eq!(row.get::<&str, _>(0), ids, "{}: {table}", file.display());
        }
    }
    Ok(())
}
