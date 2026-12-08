use super::{RefreshMode, SyncCatalog, plan_sync};
use crate::{
    catalog::planner_child::{CopyCatalog, CopyColumn, CopyTable},
    config::compiled::{ColumnRule, SourceFilterPolicy, TableFilter},
    predicate::Predicate,
};

#[test]
fn chooses_table_filter_then_first_matching_rule_then_shared_filter() {
    let catalog = CopyCatalog {
        tables: vec![
            layout("explicit", &["a", "b"]),
            layout("two_matches", &["a", "b"]),
            layout("one_match", &["b"]),
            layout("fallback", &["c"]),
        ],
        filter_tables: Vec::new(),
    };
    let filters = SourceFilterPolicy {
        shared: Some(predicate("shared")),
        table_rules: vec![
            ColumnRule {
                has_column: "a".to_owned(),
                condition: predicate("rule_a"),
            },
            ColumnRule {
                has_column: "b".to_owned(),
                condition: predicate("rule_b"),
            },
        ],
        ignore_extension_config_dump_filter: false,
        table_filters: vec![
            TableFilter {
                table: "public.explicit".parse().unwrap(),
                has_column: Some("a".into()),
                condition: predicate("explicit"),
            },
            TableFilter {
                table: "public.two_matches".parse().unwrap(),
                has_column: Some("A".into()),
                condition: predicate("unused"),
            },
            TableFilter {
                table: "public.fallback".parse().unwrap(),
                has_column: Some("missing".into()),
                condition: predicate("unused"),
            },
        ],
    };

    let deletes = [TableFilter {
        table: "public.two_matches".parse().unwrap(),
        has_column: None,
        condition: predicate("delete_override"),
    }];
    let catalog = selection(catalog);
    let plan = plan_sync(&catalog, &filters, &deletes, RefreshMode::Delete).unwrap();
    let clauses: Vec<_> = plan
        .tables
        .iter()
        .map(|table| {
            (
                table.copy_filter.unwrap().sql.as_str(),
                table.delete_filter.unwrap().sql.as_str(),
            )
        })
        .collect();
    assert_eq!(
        clauses,
        [
            ("explicit", "explicit"),
            ("rule_a", "delete_override"),
            ("rule_b", "rule_b"),
            ("shared", "shared"),
        ]
    );
}

#[test]
fn chooses_all_rows_when_no_filter_matches() {
    let catalog = CopyCatalog {
        tables: vec![layout("items", &["id"])],
        filter_tables: Vec::new(),
    };
    let filters = SourceFilterPolicy {
        shared: None,
        table_rules: vec![ColumnRule {
            has_column: "missing".into(),
            condition: predicate("unused"),
        }],
        ignore_extension_config_dump_filter: false,
        table_filters: vec![TableFilter {
            table: "public.items".parse().unwrap(),
            has_column: Some("missing".into()),
            condition: predicate("unused"),
        }],
    };

    let catalog = selection(catalog);
    let plan = plan_sync(&catalog, &filters, &[], RefreshMode::Delete).unwrap();
    assert!(plan.tables[0].copy_filter.is_none());
    assert!(plan.tables[0].delete_filter.is_none());
}

fn layout(name: &str, columns: &[&str]) -> CopyTable {
    CopyTable {
        name: format!("public.{name}").parse().unwrap(),
        ancestors: Vec::new(),
        extension_config_filter: None,
        partition_root: None,
        columns: columns
            .iter()
            .map(|&name| CopyColumn {
                name: name.into(),
                generated: false,
            })
            .collect(),
    }
}

fn predicate(sql: &str) -> Predicate {
    Predicate {
        sql: sql.into(),
        parameters: Vec::new(),
    }
}

fn selection(catalog: CopyCatalog) -> SyncCatalog {
    SyncCatalog {
        catalog,
        selected: Default::default(),
        partition_parents: Default::default(),
        hash_leaf_roots: Default::default(),
        hash_roots: Default::default(),
    }
}

#[test]
fn partition_filters_fall_back_to_the_parent_but_inherited_tables_do_not() {
    let mut january = layout("january", &["color"]);
    let mut february = layout("february", &["color"]);
    let mut inherited = layout("inherited", &["color"]);
    let orders = layout("orders", &["color"]).name;
    let parent = layout("parent", &["color"]).name;
    january.ancestors = vec![orders.clone()];
    february.ancestors = vec![orders.clone()];
    inherited.ancestors = vec![parent.clone()];
    let filters = SourceFilterPolicy {
        shared: Some(predicate("general")),
        table_rules: Vec::new(),
        ignore_extension_config_dump_filter: false,
        table_filters: [
            (orders.clone(), "parent filter"),
            (parent.clone(), "ordinary parent filter"),
            (january.name.clone(), "january filter"),
        ]
        .into_iter()
        .map(|(table, condition)| TableFilter {
            table,
            has_column: None,
            condition: predicate(condition),
        })
        .collect(),
    };
    let mut source = selection(CopyCatalog {
        filter_tables: vec![orders.clone(), parent],
        tables: vec![january, february, inherited],
    });
    source.partition_parents.insert(orders);
    let plan = plan_sync(&source, &filters, &[], RefreshMode::Delete).unwrap();
    let conditions: Vec<_> = plan
        .tables
        .iter()
        .map(|table| {
            (
                table.layout.name.table(),
                table.copy_filter.unwrap().sql.as_str(),
            )
        })
        .collect();
    assert_eq!(
        conditions,
        [
            ("january", "january filter"),
            ("february", "parent filter"),
            ("inherited", "general"),
        ]
    );
}
