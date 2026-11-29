use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Result, ensure};

use crate::{
    catalog::{Catalog, TableLayout},
    config::compiled::{ColumnRule, SourceFilterPolicy, TableFilter},
    predicate::Predicate,
    table::QualifiedTable,
};

pub struct SyncPlan<'a> {
    pub tables: Vec<SyncTable<'a>>,
}

pub struct SyncTable<'a> {
    pub layout: &'a TableLayout,
    pub copy_filter: Option<&'a Predicate>,
    pub delete_filter: Option<&'a Predicate>,
}

pub fn plan_sync<'a>(
    catalog: &'a Catalog,
    filters: &'a SourceFilterPolicy,
    delete_filters: &'a [TableFilter],
) -> Result<SyncPlan<'a>> {
    let table_filters = index_table_filters(
        catalog.tables.iter().map(|layout| &layout.name),
        &filters.table_filters,
        "source row filters",
    )?;
    let delete_filters = index_table_filters(
        catalog.tables.iter().map(|layout| &layout.name),
        delete_filters,
        "destination delete filters",
    )?;
    let tables = catalog
        .tables
        .iter()
        .map(|layout| {
            let copy_filter = table_filters
                .get(&layout.name)
                .filter(|filter| {
                    filter
                        .has_column
                        .as_deref()
                        .is_none_or(|name| layout.has_column(name))
                })
                .map(|filter| &filter.condition)
                .or_else(|| first_matching_rule_filter(layout, &filters.table_rules))
                .or(filters.shared.as_ref());
            let delete_filter = delete_filters
                .get(&layout.name)
                .map(|filter| &filter.condition)
                .or(copy_filter);
            SyncTable {
                layout,
                copy_filter,
                delete_filter,
            }
        })
        .collect();
    Ok(SyncPlan { tables })
}

fn first_matching_rule_filter<'a>(
    layout: &TableLayout,
    rules: &'a [ColumnRule],
) -> Option<&'a Predicate> {
    rules
        .iter()
        .find(|rule| layout.has_column(&rule.has_column))
        .map(|rule| &rule.condition)
}

fn index_table_filters<'table, 'filter>(
    selected_tables: impl IntoIterator<Item = &'table QualifiedTable>,
    filters: &'filter [TableFilter],
    field: &str,
) -> Result<BTreeMap<&'filter QualifiedTable, &'filter TableFilter>> {
    let selected: BTreeSet<_> = selected_tables.into_iter().collect();
    let mut by_table = BTreeMap::new();
    for filter in filters {
        ensure!(
            selected.contains(&filter.table),
            "Table {} in {field} is outside the selected tables",
            filter.table
        );
        ensure!(
            by_table.insert(&filter.table, filter).is_none(),
            "Duplicate table {} in {field}",
            filter.table
        );
    }
    Ok(by_table)
}

#[cfg(test)]
mod tests;
