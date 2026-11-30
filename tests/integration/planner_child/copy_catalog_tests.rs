use super::{PostgresTestDatabase, planner_command};
use anyhow::Result;
use pgex::{
    catalog::planner_child::{PlannerChild, Profile},
    connection::Row,
    table::QualifiedTable,
};

#[tokio::test]
async fn copy_catalog_joins_only_selected_copy_entries_and_holds_their_locks() -> Result<()> {
    let db = PostgresTestDatabase::start_pg18().await?;
    let connector = db.connector().await?;
    let observer = connector.connect().await?;
    let sql = observer.client();
    sql.batch_execute(
        "CREATE TABLE range_root (id int, doubled int GENERATED ALWAYS AS (id * 2) STORED)
             PARTITION BY RANGE (id);
         CREATE TABLE range_leaf PARTITION OF range_root DEFAULT;
         CREATE TABLE hash_root (id int) PARTITION BY HASH (id);
         CREATE TABLE hash_first PARTITION OF hash_root FOR VALUES WITH (MODULUS 2, REMAINDER 0);
         CREATE TABLE hash_second PARTITION OF hash_root FOR VALUES WITH (MODULUS 2, REMAINDER 1);
         CREATE TABLE omitted (id int)",
    )
    .await?;
    let selected: [QualifiedTable; 2] =
        ["public.range_root".parse()?, "public.hash_first".parse()?];
    let (lease, plan) = PlannerChild::start_with_command(
        planner_command(None)?,
        &connector,
        Profile::TablesOnly,
        &selected,
        &Default::default(),
        None,
    )
    .await?;
    plan.validate_selected_tables(&selected)?;
    let catalog = plan.copy_catalog()?;
    assert_eq!(catalog.filter_tables, selected);
    assert_eq!(
        catalog
            .tables
            .iter()
            .map(|table| table.name.table())
            .collect::<Vec<_>>(),
        ["hash_first", "range_leaf"]
    );

    let hash = &catalog.tables[0];
    let root = hash.partition_root.as_ref().expect("hash root");
    assert_eq!(root.name.table(), "hash_root");
    assert_eq!(root.selected_leaf_count, 1);
    assert_eq!(hash.ancestors, [root.name.clone()]);

    let range = &catalog.tables[1];
    assert!(range.partition_root.is_none());
    assert_eq!(range.ancestors, [selected[0].clone()]);
    assert_eq!(
        range
            .columns
            .iter()
            .map(|column| (column.name.as_str(), column.generated))
            .collect::<Vec<_>>(),
        [("id", false), ("doubled", true)]
    );

    let locks = sql
        .query(
            "SELECT c.relname::text FROM pg_catalog.pg_locks l
         JOIN pg_catalog.pg_class c ON c.oid = l.relation
         WHERE l.pid = $1 AND l.granted AND l.mode = 'AccessShareLock'
           AND c.relname IN ('hash_first', 'range_leaf', 'omitted')
         ORDER BY c.relname",
            &[&plan.backend_pid],
        )
        .await?;
    let names = locks
        .iter()
        .map(|row| row.get::<&str, _>(0))
        .collect::<Vec<_>>();
    assert_eq!(names, ["hash_first", "range_leaf"]);

    lease.finish().await?;
    sql.batch_execute(
        "BEGIN; LOCK TABLE hash_first, range_leaf IN ACCESS EXCLUSIVE MODE NOWAIT; ROLLBACK",
    )
    .await?;
    Ok(())
}
