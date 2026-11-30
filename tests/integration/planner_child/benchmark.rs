//! Run in release mode with --ignored --nocapture. No target is opened.
use super::{PostgresTestDatabase, archive, planner_command};
use anyhow::{Result, ensure};
use pgex::{
    catalog::planner_child::{PlannerChild, Profile},
    connection::Row,
};
use std::time::Duration;

const TABLES: usize = 128;
const RUNS: usize = 12;

fn median(samples: &[Duration]) -> f64 {
    let mut sorted = samples.to_vec();
    sorted.sort_unstable();
    let n = sorted.len();
    (sorted[(n - 1) / 2].as_secs_f64() + sorted[n / 2].as_secs_f64()) * 500.
}

#[tokio::test]
#[ignore = "local PG18 planner stage benchmark"]
async fn measure_planner_stages() -> Result<()> {
    let db = PostgresTestDatabase::start_pg18().await?;
    let local = db.connector().await?;
    let observer = local.connect().await?;
    let sql = observer.client();
    assert_eq!(
        sql.query_one("SHOW server_version_num", &[])
            .await?
            .get::<String, _>(0),
        "180007"
    );
    sql.batch_execute(
        "CREATE SCHEMA bench;
        CREATE FUNCTION bench.twice(i integer) RETURNS integer LANGUAGE sql IMMUTABLE RETURN i * 2;
        CREATE TABLE bench.root (id integer PRIMARY KEY);
        CREATE MATERIALIZED VIEW bench.summary AS SELECT id FROM bench.root",
    )
    .await?;
    for i in 0..TABLES {
        let name = format!("item_{i:03}");
        sql.batch_execute(&format!("CREATE TABLE bench.{name}(id integer PRIMARY KEY, parent_id integer REFERENCES bench.root);
            CREATE INDEX ON bench.{name}(bench.twice(id)); COMMENT ON TABLE bench.{name} IS 'fixture'")).await?;
    }
    for (profile, full) in [(Profile::Clone, true), (Profile::SchemaOnly, false)] {
        for partial in [true, false] {
            let selection = if partial {
                vec!["bench.item_000".parse()?]
            } else {
                vec![]
            };
            let names = if partial && !full {
                vec!["bench.item_000"]
            } else {
                vec![]
            };
            let mut expected = None;
            let mut runs = Vec::new();
            for iteration in 0..=RUNS {
                let (source_lease, result) = PlannerChild::start_with_command(
                    planner_command(None)?,
                    &local,
                    profile,
                    &selection,
                    &Default::default(),
                    None,
                )
                .await?;
                let locks = sql.query("SELECT c.relname::text FROM pg_locks l JOIN pg_class c ON c.oid=l.relation
                        WHERE l.pid=$1 AND l.granted AND l.mode='AccessShareLock'
                        AND c.relnamespace='bench'::regnamespace AND c.relkind IN ('r','p') ORDER BY c.relname",
                        &[&result.backend_pid]).await?;
                let locked: Vec<String> = locks.iter().map(|row| row.get(0)).collect();
                assert!(locked.iter().any(|name| name == "item_000"), "{locked:?}");
                if partial && !full {
                    assert_eq!(locked, ["item_000"]);
                }
                if expected.is_none() {
                    let mut stock = archive::stock(&db, source_lease.snapshot_id(), full, &names)?;
                    if partial && full {
                        stock.pre_data.retain(|a| {
                            let tag = String::from_utf8_lossy(&a.tag);
                            !tag.contains("item_") || tag.contains("item_000")
                        });
                        stock.pre_data.retain(|a| a.tag != b"summary");
                        stock.post_data.retain(|a| {
                            a.tag.starts_with(b"item_000") || a.tag == b"root root_pkey"
                        });
                        stock
                            .prerequisite_table_ids
                            .push(stock.pre_data.iter().find(|a| a.tag == b"root").unwrap().id);
                    }
                    expected = Some(stock);
                }
                ensure!(
                    Some(&result.actions) == expected.as_ref(),
                    "Direct planner differs from stock"
                );
                let t = result.timing;
                assert_eq!(
                    t.through_plan,
                    t.stages.iter().map(|(_, time)| *time).sum::<Duration>()
                );
                if iteration > 0 {
                    runs.push(t);
                }
                source_lease.finish().await?;
            }
            let plan = expected.unwrap();
            let mut sorted: Vec<_> = runs.iter().map(|r| r.through_plan).collect();
            sorted.sort_unstable();
            println!(
                "full={full} tables={} runs={RUNS} pre={} post={} total_ms={:.3} range_ms={:.2}..{:.2}",
                if partial { 1 } else { TABLES + 1 },
                plan.pre_data.len(),
                plan.post_data.len(),
                median(&sorted),
                sorted[0].as_secs_f64() * 1000.,
                sorted[RUNS - 1].as_secs_f64() * 1000.
            );
            for (j, (name, _)) in runs[0].stages.iter().enumerate() {
                let durations: Vec<_> = runs.iter().map(|r| r.stages[j].1).collect();
                println!("  {name} {:.3} ms", median(&durations));
            }
        }
    }
    Ok(())
}
