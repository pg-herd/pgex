use std::path::Path;

use anyhow::Result;
use pgex::connection::{Client, Row};

use super::{PostgresTestDatabase, sync_command};

#[tokio::test]
async fn hash_partition_config_example() -> Result<()> {
    let (source, target) =
        tokio::try_join!(PostgresTestDatabase::start(), PostgresTestDatabase::start())?;
    let src = source.connector().await?.connect().await?;
    let dst = target.connector().await?.connect().await?;
    let schema = "
        CREATE TABLE people (shard int, name text, color text, active bool) PARTITION BY HASH (shard);
        CREATE TABLE people_0 PARTITION OF people FOR VALUES WITH (modulus 3, remainder 0);
        CREATE TABLE people_1 PARTITION OF people FOR VALUES WITH (modulus 3, remainder 1);
        CREATE TABLE people_2 PARTITION OF people FOR VALUES WITH (modulus 3, remainder 2)";
    for db in [&src, &dst] {
        db.client().batch_execute(schema).await?;
    }
    // Ask PostgreSQL for one integer routed to each leaf so the example can
    // place a named person in a particular partition on both databases.
    let mut keys = [0_i32; 3];
    for (leaf, key) in keys.iter_mut().enumerate() {
        *key = src
            .client()
            .query_one(
                "SELECT i FROM generate_series(1, 100) AS i
             WHERE satisfies_hash_partition('people'::regclass, 3, $1, i) LIMIT 1",
                &[&(leaf as i32)],
            )
            .await?
            .try_get(0)?;
    }
    src.client()
        .execute(
            "INSERT INTO people VALUES
            ($1, 'Ada',  'blue', true),
            ($2, 'Ben',  'blue', true),
            ($3, 'Cara', 'blue', true),
            ($1, 'Drew', 'blue', false),
            ($2, 'Eli',  'red',  true)",
            &[&keys[0], &keys[1], &keys[2]],
        )
        .await?;
    dst.client()
        .execute(
            "INSERT INTO people VALUES
            ($1, 'Rosa', 'red',  true),
            ($2, 'Theo', 'blue', true),
            ($3, 'Uma',  'blue', false)",
            &[&keys[0], &keys[1], &keys[2]],
        )
        .await?;

    print_people("Source", src.client()).await?;
    print_people("Destination before sync", dst.client()).await?;
    let config = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/hash-partition-sync.yml");
    let output = sync_command(&source, &source.connection_string, &target)
        .arg("--config")
        .arg(config)
        .output()
        .await?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let remaining = print_people("Destination after sync", dst.client()).await?;
    assert_eq!(remaining, ["Ada", "Ben", "Rosa"]);
    Ok(())
}

async fn print_people(label: &str, db: &Client) -> Result<Vec<String>> {
    println!("{label}:");
    let mut names = Vec::new();
    for row in db
        .query(
            "SELECT tableoid::regclass::text, name, color, active FROM people ORDER BY name",
            &[],
        )
        .await?
    {
        let leaf: String = row.try_get(0)?;
        let name: String = row.try_get(1)?;
        let color: String = row.try_get(2)?;
        let active: bool = row.try_get(3)?;
        println!("  {leaf}  {name:<5}  {color:<4}  active={active}");
        names.push(name);
    }
    Ok(names)
}
