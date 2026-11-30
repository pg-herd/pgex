use super::{PostgresTestDatabase, archive, planner_command};
use anyhow::{Context, Result};
use pgex::{
    catalog::planner_child::{PlannerChild, Profile},
    connection::Row,
    snapshot::{SnapshotOptions, SnapshotTimeouts},
};

#[tokio::test]
#[ignore = "requires PostgreSQL 15 through 19 Docker images"]
async fn planner_runs_on_postgres_15_through_19() -> Result<()> {
    for (tag, major) in [
        ("15-bookworm", 15),
        ("16-bookworm", 16),
        ("17.12-bookworm", 17),
        ("18.7-bookworm", 18),
        ("19.0-bookworm", 19),
    ] {
        let db = PostgresTestDatabase::start_with_image(tag, None).await?;
        let connector = db.connector().await?;
        let source = connector.connect().await?;
        let sql = source.client();
        let version = sql.query_one("SHOW server_version_num", &[]).await?;
        assert_eq!(version.get::<String, _>(0).parse::<i32>()? / 10_000, major);
        sql.batch_execute(
            "CREATE TABLE public.version_probe(id int PRIMARY KEY);
             INSERT INTO public.version_probe VALUES (15)",
        )
        .await?;
        for profile in [Profile::SchemaOnly, Profile::Clone] {
            let (lease, plan) = PlannerChild::start_with_command(
                planner_command(None)?,
                &connector,
                profile,
                &[],
                &SnapshotOptions {
                    exporter_timeouts: SnapshotTimeouts {
                        idle_in_transaction_ms: 45_000,
                        ..Default::default()
                    },
                    ..Default::default()
                },
                None,
            )
            .await
            .with_context(|| format!("Plan {profile:?} against postgres:{tag}"))?;
            let table = plan
                .actions
                .pre_data
                .iter()
                .find(|entry| entry.tag == b"version_probe")
                .expect("pre-data table");
            assert!(plan.actions.post_data.iter().any(|entry| {
                entry.tag == b"version_probe version_probe_pkey"
                    && entry.prerequisites.contains(&table.id)
            }));
            assert!(
                plan.table_layouts
                    .iter()
                    .any(|table| table.name == b"version_probe")
            );
            let snapshot = sql.quote_literal(lease.snapshot_id()).await?;
            sql.batch_execute(&format!(
                "BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY; SET TRANSACTION SNAPSHOT {snapshot}"
            )).await?;
            {
                let mut guard = sql.connection().await?;
                let mut copy = guard
                    .get()
                    .await?
                    .copy_out_raw("COPY public.version_probe TO STDOUT")
                    .await?;
                assert_eq!(copy.next_chunk().await?.unwrap().as_ref(), b"15\n");
                assert!(copy.next_chunk().await?.is_none());
            }
            sql.batch_execute("ROLLBACK").await?;
            lease.finish().await?;
        }
        println!("postgres:{tag} passed both planner profiles and COPY");
    }
    Ok(())
}

#[tokio::test]
async fn ordered_plan_and_copy_reader_share_exported_snapshot() -> Result<()> {
    let db = PostgresTestDatabase::start_pg18().await?;
    let connector = db.connector().await?;
    let observer = connector.connect().await?;
    let sql = observer.client();
    let version = sql.query_one("SHOW server_version_num", &[]).await?;
    assert_eq!(version.get::<String, _>(0), "180007");
    sql.batch_execute(
        "CREATE TABLE public.source_probe(id int PRIMARY KEY);
         INSERT INTO public.source_probe VALUES (1);
         CREATE FUNCTION public.plus_one(x int) RETURNS int
             LANGUAGE sql IMMUTABLE RETURN x + 1;
         CREATE INDEX source_expression ON public.source_probe (public.plus_one(id));
         COMMENT ON TABLE public.source_probe IS 'child fixture';
         GRANT SELECT (id) ON public.source_probe TO PUBLIC;
         CREATE MATERIALIZED VIEW public.first_view AS SELECT * FROM public.source_probe;
         CREATE MATERIALIZED VIEW public.second_view AS SELECT * FROM public.first_view",
    )
    .await?;
    // Optional launcher for measuring only the successful child's lifetime.
    // Failure and reaping tests always spawn the binary under test directly.
    let launcher = std::env::var_os("PGEX_TEST_PLANNER_RSS").map(|_| {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/integration/planner_child/measure-rss.sh")
    });
    for full in [false, true] {
        sql.batch_execute("DELETE FROM public.source_probe WHERE id=2")
            .await?;
        let profile = if full {
            Profile::Clone
        } else {
            Profile::SchemaOnly
        };
        let (source_lease, result) = PlannerChild::start_with_command(
            planner_command(launcher.as_deref())?,
            &connector,
            profile,
            &[],
            &Default::default(),
            None,
        )
        .await?;
        let (stock_actions, stock_copy_oids) =
            archive::stock_with_copy_oids(&db, source_lease.snapshot_id(), full, &[])?;
        assert_eq!(result.actions, stock_actions);
        let mut copy_oids: Vec<_> = result
            .copy_tables
            .iter()
            .map(|entry| entry.relation_oid)
            .collect();
        copy_oids.sort_unstable();
        assert_eq!(copy_oids, stock_copy_oids);
        let snapshot_id = sql.quote_literal(source_lease.snapshot_id()).await?;
        sql.batch_execute(&format!(
            "BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY; SET TRANSACTION SNAPSHOT {snapshot_id}"
        )).await?;
        let snapshot = sql
            .query_one("SELECT pg_current_snapshot()::text", &[])
            .await?
            .get::<String, _>(0);
        sql.batch_execute("ROLLBACK").await?;
        let pre = &result.actions.pre_data;
        let source = pre
            .iter()
            .position(|e| e.tag == b"source_probe" && e.description == b"TABLE")
            .unwrap();
        let first = pre
            .iter()
            .position(|e| e.tag == b"first_view" && e.description == b"MATERIALIZED VIEW")
            .unwrap();
        let second = pre
            .iter()
            .position(|e| e.tag == b"second_view" && e.description == b"MATERIALIZED VIEW")
            .unwrap();
        assert!(source < first && first < second);
        assert!(pre[first].prerequisites.contains(&pre[source].id));
        assert!(pre[second].prerequisites.contains(&pre[first].id));
        let post = &result.actions.post_data;
        let function = pre
            .iter()
            .find(|e| e.description == b"FUNCTION" && e.tag.starts_with(b"plus_one("))
            .unwrap();
        let index = post.iter().find(|e| e.tag == b"source_expression").unwrap();
        assert!(index.prerequisites.contains(&pre[source].id));
        assert!(index.prerequisites.contains(&function.id));
        let pk = post
            .iter()
            .find(|e| e.tag.ends_with(b"source_probe_pkey"))
            .unwrap();
        assert!(pk.prerequisites.contains(&pre[source].id));
        let refresh: Vec<_> = post
            .iter()
            .filter(|e| e.description == b"MATERIALIZED VIEW DATA")
            .collect();
        if full {
            assert_eq!(refresh.len(), 2);
            assert_eq!(refresh[0].tag, b"first_view");
            assert_eq!(refresh[1].tag, b"second_view");
            assert!(refresh[1].prerequisites.contains(&refresh[0].id));
        } else {
            assert!(refresh.is_empty());
        }
        let locked = sql.query_one(
            "SELECT EXISTS(SELECT FROM pg_locks WHERE pid = $1
             AND relation = 'public.source_probe'::regclass AND mode = 'AccessShareLock' AND granted)",
            &[&result.backend_pid],
        ).await?;
        assert!(locked.get::<bool, _>(0));
        sql.batch_execute("INSERT INTO public.source_probe VALUES (2)")
            .await?;
        let worker = connector.connect().await?;
        worker
            .client()
            .batch_execute("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY")
            .await?;
        worker
            .client()
            .batch_execute(&format!("SET TRANSACTION SNAPSHOT {snapshot_id}"))
            .await?;
        worker
            .client()
            .batch_execute("LOCK TABLE public.source_probe IN ACCESS SHARE MODE NOWAIT")
            .await?;
        let stamp = worker
            .client()
            .query_one("SELECT pg_backend_pid(), pg_current_snapshot()::text", &[])
            .await?;
        assert_ne!(stamp.get::<i32, _>(0), result.backend_pid);
        assert_eq!(stamp.get::<String, _>(1), snapshot);
        {
            let mut guard = worker.client().connection().await?;
            let mut copy = guard
                .get()
                .await?
                .copy_out_raw("COPY public.source_probe TO STDOUT")
                .await?;
            assert_eq!(copy.next_chunk().await?.unwrap().as_ref(), b"1\n");
            assert!(copy.next_chunk().await?.is_none());
        }
        worker.client().batch_execute("COMMIT").await?;
        // The worker has released its own lock. Only pg_dump still holds one.
        let error = sql
            .batch_execute("BEGIN; LOCK TABLE public.source_probe IN ACCESS EXCLUSIVE MODE NOWAIT")
            .await
            .unwrap_err();
        assert_eq!(crate::postgres::sql_state(&error).as_deref(), Some("55P03"));
        sql.batch_execute("ROLLBACK").await?;
        source_lease.finish().await?;
        sql.batch_execute(
            "BEGIN; LOCK TABLE public.source_probe IN ACCESS EXCLUSIVE MODE NOWAIT; ROLLBACK",
        )
        .await?;
        sql.batch_execute("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY")
            .await?;
        let error = sql
            .batch_execute(&format!("SET TRANSACTION SNAPSHOT {snapshot_id}"))
            .await
            .unwrap_err();
        assert_eq!(crate::postgres::sql_state(&error).as_deref(), Some("42704"));
        sql.batch_execute("ROLLBACK").await?;
    }
    Ok(())
}

#[tokio::test]
async fn child_exports_the_snapshot_used_during_discovery() -> Result<()> {
    use std::time::Duration;

    let db = PostgresTestDatabase::start_pg18().await?;
    let connector = db.connector().await?;
    let blocker = connector.connect().await?;
    let observer = connector.connect().await?;
    blocker
        .client()
        .batch_execute("CREATE TABLE public.snapshot_anchor(id int)")
        .await?;
    blocker
        .client()
        .batch_execute("BEGIN; LOCK TABLE public.snapshot_anchor IN ACCESS EXCLUSIVE MODE")
        .await?;
    let task = tokio::spawn(async move {
        PlannerChild::start_with_command(
            planner_command(None)?,
            &connector,
            Profile::Clone,
            &[],
            &Default::default(),
            None,
        )
        .await
    });
    // The child has taken its snapshot and reached the stock getTables lock.
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let waiting = observer.client().query_one(
                "SELECT EXISTS(SELECT FROM pg_locks WHERE relation='public.snapshot_anchor'::regclass
                 AND mode='AccessShareLock' AND NOT granted)", &[],
            ).await?;
            if waiting.get::<bool, _>(0) {
                return anyhow::Ok(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }).await??;
    // This function commits before export but after discovery took its snapshot.
    // A freshly taken snapshot would include it.
    observer
        .client()
        .batch_execute(
            "CREATE FUNCTION public.after_discovery_started() RETURNS int LANGUAGE sql RETURN 42",
        )
        .await?;
    blocker.client().batch_execute("ROLLBACK").await?;
    let (source_lease, plan) = tokio::time::timeout(Duration::from_secs(10), task).await???;
    assert!(
        !plan
            .actions
            .pre_data
            .iter()
            .any(|e| e.tag.starts_with(b"after_discovery_started"))
    );
    assert_eq!(
        plan.actions,
        archive::stock(&db, source_lease.snapshot_id(), true, &[])?
    );
    source_lease.finish().await
}
