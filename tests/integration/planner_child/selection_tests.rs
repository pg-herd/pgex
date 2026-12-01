use super::{PostgresTestDatabase, archive, planner_command};
use anyhow::Result;
use pgex::{
    catalog::planner_child::{PlannerChild, Profile},
    config::compiled::SourceFilterPolicy,
    connection::Row,
    plan::{
        copy_selection::select_tables_for_sync,
        planner::{RefreshMode, plan_sync},
    },
    snapshot::{SnapshotOptions, SnapshotTimeouts, with_source_readers},
    targets::{DEFAULT_COMMIT_GROUP_MIB, PostgresTarget, PostgresTargetOptions, Target},
};

#[tokio::test]
async fn clone_selects_after_discovery_and_schema_only_keeps_stock_table_filter() -> Result<()> {
    let db = PostgresTestDatabase::start_pg18().await?;
    let connector = db.connector().await?;
    let observer = connector.connect().await?;
    let sql = observer.client();
    sql.batch_execute(
        "CREATE TABLE chosen(id serial PRIMARY KEY); CREATE TABLE omitted(i int);
        COMMENT ON TABLE chosen IS 'parent selection'",
    )
    .await?;
    sql.batch_execute("ALTER ROLE pgex_test SET log_statement = 'all'")
        .await?;
    for profile in [Profile::Clone, Profile::SchemaOnly, Profile::TablesOnly] {
        let full = profile == Profile::Clone;
        let before = db.stderr().await?;
        // Both selective profiles lock the requested table, leaving omitted tables alone.
        if !full {
            sql.batch_execute("BEGIN; LOCK TABLE omitted IN ACCESS EXCLUSIVE MODE")
                .await?;
        }
        let selected = ["public.chosen".parse()?];
        let exporter_timeouts = if full {
            SnapshotTimeouts {
                transaction_ms: 60_000,
                idle_in_transaction_ms: 45_000,
            }
        } else {
            SnapshotTimeouts::default()
        };
        let (source_lease, result) = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            PlannerChild::start_with_command(
                planner_command(None)?,
                &connector,
                profile,
                &selected,
                &SnapshotOptions {
                    exporter_timeouts,
                    ..Default::default()
                },
                None,
            ),
        )
        .await??;
        result.validate_selected_tables(&selected)?;
        let locks=sql.query_one("SELECT
            EXISTS(SELECT FROM pg_locks WHERE pid=$1 AND relation='chosen'::regclass AND mode='AccessShareLock' AND granted),
            EXISTS(SELECT FROM pg_locks WHERE pid=$1 AND relation='omitted'::regclass)", &[&result.backend_pid]).await?;
        assert!(locks.get::<bool, _>(0));
        assert_eq!(locks.get::<bool, _>(1), full);
        let log = db.stderr().await?;
        let trace = log
            .strip_prefix(&before)
            .expect("appended PostgreSQL server trace");
        let child_pid = format!("[{}]", result.backend_pid);
        let inventory = "SELECT c.tableoid, c.oid, c.relname, c.relnamespace";
        let setup_statements: Vec<_> = trace[..trace.find(inventory).unwrap()]
            .lines()
            .filter(|line| line.contains(&child_pid))
            .filter_map(|line| line.split_once("statement: ").map(|(_, sql)| sql))
            .collect();
        assert!(
            setup_statements.windows(2).any(|statements| statements
                == [
                    "BEGIN",
                    "SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY"
                ]),
            "pg_dump transaction setup did not precede discovery: {setup_statements:?}"
        );
        for statement in [
            format!(
                "SET LOCAL transaction_timeout = {}",
                exporter_timeouts.transaction_ms
            ),
            format!(
                "SET LOCAL idle_in_transaction_session_timeout = {}",
                exporter_timeouts.idle_in_transaction_ms
            ),
        ] {
            assert_eq!(
                setup_statements
                    .iter()
                    .any(|sql| sql.starts_with(&statement)),
                full
            );
        }
        assert!(setup_statements.contains(&"SET LOCAL client_connection_check_interval = 1000"));
        assert!(!trace.contains("SET TRANSACTION SNAPSHOT"));
        assert_eq!(
            trace.matches(inventory).count(),
            1,
            "relation inventory was read twice"
        );
        assert!(!trace.contains("SELECT c.oid FROM generate_subscripts"));
        assert_eq!(
            trace
                .matches("OPERATOR(pg_catalog.=) c.relnamespace")
                .count(),
            1,
            "each profile runs the upstream name lookup"
        );
        assert_eq!(
            trace
                .matches("WITH RECURSIVE partition_tree (relid)")
                .count(),
            usize::from(profile != Profile::SchemaOnly),
            "clone and sync both use upstream descendant expansion"
        );
        let lock = if full {
            "statement: LOCK TABLE public.chosen, public.omitted IN ACCESS SHARE MODE"
        } else {
            "statement: LOCK TABLE public.chosen IN ACCESS SHARE MODE"
        };
        let lock_line = trace
            .lines()
            .find(|line| line.contains(lock))
            .expect("stock getTables lock");
        assert_eq!(trace.matches("statement: LOCK TABLE ").count(), 1);
        assert!(lock_line.contains(&child_pid));
        let export = "SELECT pg_catalog.pg_export_snapshot()";
        let export_line = trace.lines().find(|line| line.contains(export)).unwrap();
        assert!(export_line.contains(&child_pid));
        assert!(trace.find(lock).unwrap() < trace.find(export).unwrap());
        assert!(trace.find(inventory).unwrap() < trace.find(lock).unwrap());
        let copy_catalog = result.copy_catalog()?;
        if profile == Profile::SchemaOnly {
            assert!(copy_catalog.tables.is_empty());
        } else {
            assert_eq!(copy_catalog.tables.len(), 1);
            assert_eq!(copy_catalog.tables[0].name, selected[0]);
        }
        if !full {
            sql.batch_execute("ROLLBACK").await?;
        }
        if profile == Profile::TablesOnly {
            assert!(result.actions.pre_data.is_empty());
            assert!(result.actions.post_data.is_empty());
        } else {
            let patterns: &[_] = if full { &[] } else { &["public.chosen"] };
            let mut expected = archive::stock(&db, source_lease.snapshot_id(), full, patterns)?;
            expected.pre_data.retain(|entry| entry.tag != b"omitted");
            assert_eq!(result.actions, expected);
            assert!(result.actions.pre_data.iter().any(|e| e.tag == b"chosen"));
            assert!(!result.actions.pre_data.iter().any(|e| e.tag == b"omitted"));
        }
        source_lease.finish().await?;
    }
    let before_failure = db.stderr().await?;
    let selection = ["public.chosen".parse()?, "public.missing".parse()?];
    let (source_lease, plan) = PlannerChild::start_with_command(
        planner_command(None)?,
        &connector,
        Profile::Clone,
        &selection,
        &Default::default(),
        None,
    )
    .await?;
    let failure = plan
        .validate_selected_tables(&selection)
        .expect_err("a missing selected table must fail validation");
    source_lease.finish().await?;
    assert!(format!("{failure:#}").contains("No table layout found for public.missing"));
    let log = db.stderr().await?;
    let trace = log
        .strip_prefix(&before_failure)
        .expect("appended server log");
    assert!(trace.contains("LOCK TABLE public.chosen"));
    sql.batch_execute("BEGIN; LOCK TABLE public.chosen IN ACCESS EXCLUSIVE MODE NOWAIT; ROLLBACK")
        .await?;

    sql.batch_execute("CREATE VIEW public.unsupported AS SELECT * FROM public.chosen")
        .await?;
    for (name, expected) in [
        ("public.missing", "No table layout found for public.missing"),
        ("public.unsupported", "is not a plain or partitioned table"),
    ] {
        let selected = [name.parse()?];
        let (source_lease, plan) = PlannerChild::start_with_command(
            planner_command(None)?,
            &connector,
            Profile::SchemaOnly,
            &selected,
            &Default::default(),
            None,
        )
        .await?;
        let failure = plan
            .validate_selected_tables(&selected)
            .expect_err("invalid selection must fail validation");
        source_lease.finish().await?;
        assert!(format!("{failure:#}").contains(expected), "{failure:#}");
    }
    Ok(())
}

#[tokio::test]
async fn selected_clone_keeps_transitive_schema_prerequisites_in_stock_order() -> Result<()> {
    use std::time::Duration;
    let (db, target) = tokio::try_join!(
        PostgresTestDatabase::start_pg18(),
        PostgresTestDatabase::start_pg18()
    )?;
    let connector = db.connector().await?;
    let src = connector.connect().await?;
    src.client().batch_execute("
        CREATE SCHEMA sales;
        CREATE TABLE sales.rates (id int PRIMARY KEY, rate int);
        CREATE FUNCTION sales.normalize(i int) RETURNS int LANGUAGE SQL IMMUTABLE
            RETURN i + coalesce((SELECT rate FROM sales.rates WHERE id = i), 0);
        CREATE TABLE sales.customers (id int PRIMARY KEY, note text);
        CREATE INDEX unrelated_customer_index ON sales.customers(note);
        CREATE TABLE sales.orders (id serial PRIMARY KEY, customer_id int REFERENCES sales.customers);
        CREATE INDEX orders_normalized ON sales.orders (sales.normalize(id));
        COMMENT ON INDEX sales.orders_normalized IS 'included index comment';
        GRANT SELECT(id) ON sales.orders TO PUBLIC;
        CREATE TABLE sales.shipments(id int PRIMARY KEY, order_id int REFERENCES sales.orders);
        ALTER TABLE sales.orders ADD COLUMN shipment_id int REFERENCES sales.shipments;
        CREATE TABLE public.orders(id int REFERENCES sales.orders);
        CREATE TABLE sales.omitted(id int);
    ").await?;
    let selected = ["sales.orders".parse()?, "sales.shipments".parse()?];
    let (source_lease, result) = tokio::time::timeout(
        Duration::from_secs(15),
        PlannerChild::start_with_command(
            planner_command(None)?,
            &connector,
            Profile::Clone,
            &selected,
            &Default::default(),
            None,
        ),
    )
    .await??;
    let reference = archive::stock(&db, source_lease.snapshot_id(), true, &[])?;
    let copy_catalog = result.copy_catalog()?;
    assert_eq!(
        copy_catalog
            .tables
            .iter()
            .map(|table| &table.name)
            .collect::<Vec<_>>(),
        selected.iter().collect::<Vec<_>>()
    );
    let plan = result.actions;
    for (entries, stock) in [
        (&plan.pre_data, &reference.pre_data),
        (&plan.post_data, &reference.post_data),
    ] {
        let mut ordered = stock.iter();
        for entry in entries {
            assert!(
                ordered.any(|candidate| candidate == entry),
                "changed or reordered entry: {entry:?}"
            );
        }
    }
    let all: Vec<_> = plan.pre_data.iter().chain(&plan.post_data).collect();
    let mut prereq_names: Vec<_> = all
        .iter()
        .filter(|e| plan.prerequisite_table_ids.contains(&e.id))
        .map(|e| e.tag.as_slice())
        .collect();
    prereq_names.sort();
    assert_eq!(prereq_names, [b"customers".as_slice(), b"rates"]);
    assert_eq!(
        all.iter()
            .filter(|e| e.description == b"FK CONSTRAINT")
            .count(),
        3
    );
    assert!(
        all.iter()
            .any(|e| e.description == b"ACL" && e.tag.as_slice().ends_with(b"orders.id"))
    );
    assert!(
        all.iter().any(
            |e| e.description == b"COMMENT" && e.tag.as_slice().ends_with(b"orders_normalized")
        )
    );
    assert!(!all.iter().any(|e| e.tag == b"omitted"
        || e.tag == b"unrelated_customer_index"
        || e.namespace.as_deref() == Some(b"public") && e.tag == b"orders"));

    let dst = target.connector().await?.connect().await?;
    for entry in &all {
        // The fixture target database and its owner already exist.
        if entry.description != b"DATABASE"
            && let Some(sql) = &entry.definition
        {
            dst.client()
                .batch_execute(std::str::from_utf8(sql)?)
                .await?;
        }
    }
    let counts = dst.client().query_one("SELECT
        (SELECT count(*) FROM pg_constraint WHERE connamespace = 'sales'::regnamespace AND contype='f'),
        pg_get_serial_sequence('sales.orders','id') IS NOT NULL,
        to_regclass('sales.orders_normalized') IS NOT NULL,
        to_regclass('sales.rates_pkey') IS NULL", &[]).await?;
    assert_eq!(counts.get::<i64, _>(0), 3);
    assert!(counts.get::<bool, _>(1) && counts.get::<bool, _>(2) && counts.get::<bool, _>(3));
    source_lease.finish().await
}

#[tokio::test]
async fn selective_clone_preserves_nested_partition_routing() -> Result<()> {
    let (db, target) = tokio::try_join!(
        PostgresTestDatabase::start_pg18(),
        PostgresTestDatabase::start_pg18()
    )?;
    let connector = db.connector().await?;
    connector
        .connect()
        .await?
        .client()
        .batch_execute(
            "
        CREATE TABLE events (id int PRIMARY KEY) PARTITION BY RANGE(id);
        CREATE TABLE decade PARTITION OF events FOR VALUES FROM (0) TO (10) PARTITION BY LIST(id);
        CREATE TABLE three PARTITION OF decade FOR VALUES IN (3);
        CREATE TABLE remainder PARTITION OF events DEFAULT;
        CREATE TABLE unrelated(id int);
        INSERT INTO events VALUES (3), (12);
        INSERT INTO unrelated VALUES (42);
    ",
        )
        .await?;
    let options = SnapshotOptions::default();
    let (mut source_lease, result) = PlannerChild::start_with_command(
        planner_command(None)?,
        &connector,
        Profile::Clone,
        &["public.events".parse()?],
        &options,
        None,
    )
    .await?;
    assert!(result.actions.prerequisite_table_ids.is_empty());
    let catalog = result.copy_catalog()?;
    assert_eq!(
        catalog
            .tables
            .iter()
            .map(|table| table.name.table())
            .collect::<Vec<_>>(),
        ["remainder", "three"]
    );
    let target_connector = target.connector().await?;
    let dst = target_connector.connect().await?;
    for entry in &result.actions.pre_data {
        assert_ne!(entry.tag, b"unrelated");
        if entry.description != b"DATABASE"
            && let Some(sql) = &entry.definition
        {
            dst.client()
                .batch_execute(std::str::from_utf8(sql)?)
                .await?;
        }
    }
    let row = dst
        .client()
        .query_one(
            "SELECT relkind::text FROM pg_class WHERE oid = 'public.events'::regclass",
            &[],
        )
        .await?;
    assert_eq!(row.get::<&str, _>(0), "p");
    let filters = SourceFilterPolicy {
        ignore_extension_config_dump_filter: false,
        shared: None,
        table_filters: Vec::new(),
        table_rules: Vec::new(),
    };
    let selection = select_tables_for_sync(&result, &["public.events".parse()?])?;
    let copy_plan = plan_sync(&selection, &filters, &[], RefreshMode::Append)?;
    let destination = PostgresTarget::new(
        target_connector,
        PostgresTargetOptions {
            no_locks: true,
            workers: 2_usize.try_into()?,
            commit_group_mib: DEFAULT_COMMIT_GROUP_MIB,
            replica_role: false,
            row_security_off: false,
            skip_delete: true,
            truncate: false,
        },
    );
    with_source_readers(
        &connector,
        Some(source_lease.snapshot_id().to_owned()),
        &options,
        source_lease.wait_for_source_loss(),
        async |readers| destination.sync_rows(&readers, &copy_plan).await,
    )
    .await?;
    source_lease.finish().await?;
    for entry in &result.actions.post_data {
        assert_ne!(entry.tag, b"unrelated");
        if let Some(sql) = &entry.definition {
            dst.client()
                .batch_execute(std::str::from_utf8(sql)?)
                .await?;
        }
    }
    let row = dst
        .client()
        .query_one(
            "SELECT
        (SELECT id FROM ONLY public.three), (SELECT id FROM ONLY public.remainder),
        (SELECT indisvalid FROM pg_index WHERE indexrelid = 'public.events_pkey'::regclass)",
            &[],
        )
        .await?;
    assert_eq!(row.get::<i32, _>(0), 3);
    assert_eq!(row.get::<i32, _>(1), 12);
    assert!(row.get::<bool, _>(2));
    Ok(())
}
