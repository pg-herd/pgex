use super::{PostgresTestDatabase, planner_command};
use anyhow::Result;
use pgex::{
    catalog::planner_child::{PlannerChild, Profile, SourceColumnLayout},
    connection::Row,
};

#[tokio::test]
async fn planner_reply_includes_owned_source_table_layouts() -> Result<()> {
    let db = PostgresTestDatabase::start_pg18().await?;
    let connector = db.connector().await?;
    let observer = connector.connect().await?;
    let sql = observer.client();
    sql.batch_execute(
        r#"CREATE TABLE public.layout_probe (
            "ID" integer GENERATED ALWAYS AS IDENTITY,
            discarded text,
            caption varchar(24) COLLATE "C",
            quantity integer NOT NULL DEFAULT 7,
            total integer GENERATED ALWAYS AS (quantity + 1) STORED
        );
        ALTER TABLE public.layout_probe DROP COLUMN discarded;
        CREATE TABLE public.no_columns ();
        CREATE UNLOGGED TABLE public.scratch (id integer);"#,
    )
    .await?;
    let collation = sql
        .query_one(r#"SELECT 'pg_catalog."C"'::regcollation::oid::text"#, &[])
        .await?
        .get::<String, _>(0)
        .parse::<u32>()?;

    let (source_lease, result) = PlannerChild::start_with_command(
        planner_command(None)?,
        &connector,
        Profile::Clone,
        &[],
        &Default::default(),
        None,
    )
    .await?;
    source_lease.finish().await?;
    let layout = result
        .table_layouts
        .iter()
        .find(|table| table.schema == b"public" && table.name == b"layout_probe")
        .unwrap();
    let table_action = result
        .actions
        .pre_data
        .iter()
        .find(|entry| entry.description == b"TABLE" && entry.tag == b"layout_probe")
        .unwrap();
    assert_eq!(layout.relation_oid, table_action.catalog_oid);
    assert_eq!(layout.relation_kind, u32::from(b'r'));
    assert_eq!(layout.relation_persistence, u32::from(b'p'));

    let column = |number, name: &[u8], formatted_type: &[u8]| SourceColumnLayout {
        number,
        name: name.to_vec(),
        formatted_type: formatted_type.to_vec(),
        ..SourceColumnLayout::default()
    };
    assert_eq!(
        layout.columns,
        [
            SourceColumnLayout {
                identity: u32::from(b'a'),
                not_null: true,
                ..column(1, b"ID", b"integer")
            },
            SourceColumnLayout {
                collation_oid: collation,
                ..column(3, b"caption", b"character varying(24)")
            },
            SourceColumnLayout {
                not_null: true,
                expression: Some(b"7".to_vec()),
                ..column(4, b"quantity", b"integer")
            },
            SourceColumnLayout {
                generated: u32::from(b's'),
                expression: Some(b"(quantity + 1)".to_vec()),
                ..column(5, b"total", b"integer")
            },
        ]
    );
    let empty = result
        .table_layouts
        .iter()
        .find(|table| table.schema == b"public" && table.name == b"no_columns")
        .unwrap();
    assert!(empty.columns.is_empty());
    let unlogged = result
        .table_layouts
        .iter()
        .find(|table| table.schema == b"public" && table.name == b"scratch")
        .unwrap();
    assert_eq!(unlogged.relation_persistence, u32::from(b'u'));
    eprintln!("{layout:#?}");
    Ok(())
}
