use anyhow::Result;
use pgex::{
    catalog::planner_child::{PlannerChild, Profile},
    table::QualifiedTable,
};

use super::{planner_child::planner_command, postgres::PostgresTestDatabase};

#[tokio::test]
async fn discovers_table_names_across_non_system_schemas() -> Result<()> {
    let database = PostgresTestDatabase::start().await?;
    let connector = database.connector().await?;
    let connection = connector.connect().await?;
    connection
        .client()
        .batch_execute(
            r#"
            CREATE SCHEMA selected;
            CREATE TABLE selected.events (id integer) PARTITION BY RANGE (id);
            CREATE TABLE selected.events_part PARTITION OF selected.events FOR VALUES FROM (0) TO (10);
            CREATE TABLE selected."with""quote" (id integer);
            CREATE VIEW selected.events_view AS SELECT * FROM selected.events;
            CREATE TABLE public.events (id integer);
            CREATE TABLE public.parent (id integer);
            CREATE TABLE public.child () INHERITS (public.parent);
            "#,
        )
        .await?;
    connection.close().await;
    let (lease, plan) = PlannerChild::start_with_command(
        planner_command(None)?,
        &connector,
        Profile::TablesOnly,
        &[],
        &Default::default(),
        None,
    )
    .await?;
    let catalog = plan.copy_catalog()?;
    lease.finish().await?;
    assert!(plan.actions.pre_data.is_empty());
    assert!(plan.actions.post_data.is_empty());

    assert_eq!(
        catalog
            .tables
            .iter()
            .map(|table| (table.name.schema(), table.name.table()))
            .collect::<Vec<_>>(),
        [
            ("public", "child"),
            ("public", "events"),
            ("public", "parent"),
            ("selected", "events_part"),
            ("selected", r#"with"quote"#),
        ]
    );
    let (lease, plan) = PlannerChild::start_with_command(
        planner_command(None)?,
        &connector,
        Profile::TablesOnly,
        &["public.child".parse()?],
        &Default::default(),
        None,
    )
    .await?;
    assert!(
        plan.table_layouts
            .iter()
            .any(|table| table.name == b"parent")
    );
    let catalog = plan.copy_catalog()?;
    assert_eq!(catalog.tables.len(), 1);
    assert_eq!(catalog.tables[0].name.table(), "child");
    lease.finish().await?;
    Ok(())
}

#[tokio::test]
async fn discovers_ordered_source_columns_for_copy() -> Result<()> {
    let database = PostgresTestDatabase::start().await?;
    let connector = database.connector().await?;
    let connection = connector.connect().await?;
    connection
        .client()
        .batch_execute(
            "CREATE TABLE public.\"Events$\" (
                 id integer NOT NULL,
                 removed_column integer,
                 title varchar(16),
                 title_len integer GENERATED ALWAYS AS (length(title)) STORED
             );
             ALTER TABLE public.\"Events$\" DROP COLUMN removed_column;
             CREATE TABLE public.empty_layout ();",
        )
        .await?;

    connection.close().await;

    let events: QualifiedTable = "public.Events$".parse()?;
    let empty: QualifiedTable = "public.empty_layout".parse()?;
    let (lease, plan) = PlannerChild::start_with_command(
        planner_command(None)?,
        &connector,
        Profile::TablesOnly,
        &[events.clone(), empty.clone()],
        &Default::default(),
        None,
    )
    .await?;
    let catalog = plan.copy_catalog()?;
    lease.finish().await?;

    assert_eq!(catalog.tables.len(), 2);
    assert_eq!(catalog.tables[1].name, empty);
    assert!(catalog.tables[1].columns.is_empty());
    let table = &catalog.tables[0];
    assert_eq!(table.name, events);
    let columns = &table.columns;
    assert_eq!(
        columns
            .iter()
            .map(|column| column.name.as_str())
            .collect::<Vec<_>>(),
        ["id", "title", "title_len"]
    );
    assert!(!columns[0].generated);
    assert!(!columns[1].generated);
    assert!(columns[2].generated);
    Ok(())
}
