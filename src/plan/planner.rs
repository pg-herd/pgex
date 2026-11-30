use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Result, ensure};

use crate::{
    catalog::TableLayout,
    config::compiled::{ColumnRule, SourceFilterPolicy, TableFilter},
    predicate::Predicate,
    table::QualifiedTable,
};

use super::copy_selection::SyncCatalog;

pub struct SyncPlan<'a> {
    pub tables: Vec<SyncTable<'a>>,
    pub hash_copies: Vec<HashCopy<'a>>,
}

pub struct HashCopy<'a> {
    pub destination: &'a QualifiedTable,
    pub sources: Vec<SyncTable<'a>>,
    pub delete_filter: Option<&'a Predicate>,
}

pub struct SyncTable<'a> {
    pub layout: &'a TableLayout,
    pub include_descendants: bool,
    pub copy_filter: Option<&'a Predicate>,
    pub delete_filter: Option<&'a Predicate>,
}

pub fn plan_sync<'a>(
    selection: &'a SyncCatalog,
    filters: &'a SourceFilterPolicy,
    delete_filters: &'a [TableFilter],
) -> Result<SyncPlan<'a>> {
    let catalog = &selection.catalog;
    for filter in delete_filters {
        if let Some(root) = selection.hash_leaf_roots.get(&filter.table) {
            anyhow::bail!(
                "Destination delete_where is not supported for hash partition {}. Set it on partition root {root} instead.",
                filter.table
            );
        }
    }
    let table_filters = index_table_filters(
        catalog
            .tables
            .iter()
            .map(|layout| &layout.name)
            .chain(&catalog.filter_tables),
        &filters.table_filters,
        "source row filters",
    )?;
    let delete_filters = index_table_filters(
        catalog
            .tables
            .iter()
            .map(|layout| &layout.name)
            .chain(&catalog.filter_tables),
        delete_filters,
        "destination delete filters",
    )?;
    let mut tables = Vec::new();
    let mut hash_leaves = BTreeMap::<_, Vec<_>>::new();
    for layout in &catalog.tables {
        let table = plan_table(layout, selection, filters, &table_filters, &delete_filters);
        if let Some(root) = &layout.partition_root {
            hash_leaves.entry(&root.name).or_default().push(table);
        } else {
            tables.push(table);
        }
    }

    let mut hash_copies = Vec::new();
    for (name, leaves) in hash_leaves {
        let root = &selection.hash_roots[name];
        let mut root_plan = plan_table(
            &root.layout,
            selection,
            filters,
            &table_filters,
            &delete_filters,
        );
        if root.whole_tree_selected
            && leaves
                .iter()
                .all(|leaf| leaf.copy_filter == root_plan.copy_filter)
        {
            root_plan.include_descendants = true;
            tables.push(root_plan);
        } else {
            hash_copies.push(HashCopy {
                destination: &root.layout.name,
                sources: leaves,
                delete_filter: root_plan.delete_filter,
            });
        }
    }
    Ok(SyncPlan {
        tables,
        hash_copies,
    })
}

fn plan_table<'a>(
    layout: &'a TableLayout,
    selection: &SyncCatalog,
    filters: &'a SourceFilterPolicy,
    table_filters: &BTreeMap<&QualifiedTable, &'a TableFilter>,
    delete_filters: &BTreeMap<&QualifiedTable, &'a TableFilter>,
) -> SyncTable<'a> {
    let general_filter =
        first_matching_rule_filter(layout, &filters.table_rules).or(filters.shared.as_ref());
    let copy_filter = filter_for_table(layout, selection, table_filters).or(general_filter);
    let delete_filter = if selection.hash_leaf_roots.contains_key(&layout.name) {
        None
    } else {
        filter_for_table(layout, selection, delete_filters).or(copy_filter)
    };
    SyncTable {
        layout,
        include_descendants: false,
        copy_filter,
        delete_filter,
    }
}

fn filter_for_table<'a>(
    layout: &TableLayout,
    selection: &SyncCatalog,
    filters: &BTreeMap<&QualifiedTable, &'a TableFilter>,
) -> Option<&'a Predicate> {
    let direct = matching_filter(layout, filters.get(&layout.name).copied());
    if direct.is_some() || selection.selected.contains(&layout.name) {
        return direct;
    }
    for ancestor in &layout.ancestors {
        if selection.partition_parents.contains(ancestor)
            && let Some(filter) = matching_filter(layout, filters.get(ancestor).copied())
        {
            return Some(filter);
        }
    }
    None
}

fn matching_filter<'a>(
    layout: &TableLayout,
    filter: Option<&'a TableFilter>,
) -> Option<&'a Predicate> {
    let filter = filter?;
    filter
        .has_column
        .as_deref()
        .is_none_or(|name| has_column(layout, name))
        .then_some(&filter.condition)
}

fn has_column(layout: &TableLayout, name: &str) -> bool {
    layout.columns.iter().any(|column| column.name == name)
}

fn first_matching_rule_filter<'a>(
    layout: &TableLayout,
    rules: &'a [ColumnRule],
) -> Option<&'a Predicate> {
    rules
        .iter()
        .find(|rule| has_column(layout, &rule.has_column))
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
