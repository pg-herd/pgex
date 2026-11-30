use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result};

use crate::{
    catalog::planner_child::{CopyCatalog, CopyColumn, CopyPartitionRoot, CopyTable, Planned},
    table::QualifiedTable,
};

pub struct SyncCatalog {
    pub(super) catalog: CopyCatalog,
    pub(super) selected: BTreeSet<QualifiedTable>,
    pub(super) partition_parents: BTreeSet<QualifiedTable>,
    pub(super) hash_leaf_roots: BTreeMap<QualifiedTable, QualifiedTable>,
    pub(super) hash_roots: BTreeMap<QualifiedTable, HashRoot>,
}

pub(super) struct HashRoot {
    pub(super) layout: CopyTable,
    pub(super) whole_tree_selected: bool,
}

pub fn select_tables_for_sync(
    planned: &Planned,
    selected: &[QualifiedTable],
) -> Result<SyncCatalog> {
    let mut catalog = planned.copy_catalog()?;
    let hash_leaf_roots = catalog
        .tables
        .iter()
        .filter_map(|table| {
            table
                .partition_root
                .as_ref()
                .map(|root| (table.name.clone(), root.name.clone()))
        })
        .collect();
    let hash_roots = selected_hash_roots(&catalog.tables, selected);
    let root_copies = hash_roots
        .iter()
        .filter_map(|(name, selection)| {
            if selection.available_leaves == selection.root.selected_leaf_count {
                Some(build_hash_root_copy(planned, selection).map(|layout| {
                    (name.clone(), HashRoot { layout, whole_tree_selected: selection.whole_tree_selected })
                }))
            } else {
                eprintln!("Warning: skipping {name} because its hash partition tree has leaves that COPY would omit");
                None
            }
        })
        .collect::<Result<BTreeMap<_, _>>>()?;

    let skipped_roots: BTreeSet<_> = hash_roots
        .into_keys()
        .filter(|name| !root_copies.contains_key(name))
        .collect();
    catalog.tables.retain(|table| {
        if table.dump_filter.is_some() {
            eprintln!("Warning: skipping {} because copying tables with extension dump filters is unsupported", table.name);
            return false;
        }
        !table.partition_root.as_ref().is_some_and(|root| skipped_roots.contains(&root.name))
    });
    let partition_parents = planned
        .table_layouts
        .iter()
        .filter(|layout| layout.relation_kind == u32::from(b'p'))
        .map(|layout| {
            Ok(QualifiedTable::from_catalog(
                str::from_utf8(&layout.schema)?.to_owned(),
                str::from_utf8(&layout.name)?.to_owned(),
            ))
        })
        .collect::<Result<_>>()?;
    Ok(SyncCatalog {
        catalog,
        selected: selected.iter().cloned().collect(),
        partition_parents,
        hash_leaf_roots,
        hash_roots: root_copies,
    })
}

struct HashRootSelection<'a> {
    root: &'a CopyPartitionRoot,
    leaf: &'a CopyTable,
    ancestors: &'a [QualifiedTable],
    available_leaves: u32,
    whole_tree_selected: bool,
}

fn selected_hash_roots<'a>(
    tables: &'a [CopyTable],
    selected: &[QualifiedTable],
) -> BTreeMap<QualifiedTable, HashRootSelection<'a>> {
    let mut roots = BTreeMap::new();
    for table in tables {
        let Some(root) = &table.partition_root else {
            continue;
        };
        let ancestors = table
            .ancestors
            .iter()
            .position(|ancestor| ancestor == &root.name)
            .map_or(&[][..], |index| &table.ancestors[index + 1..]);
        let whole_tree_selected = selected.is_empty()
            || selected.contains(&root.name)
            || ancestors.iter().any(|ancestor| selected.contains(ancestor));
        let entry = roots.entry(root.name.clone()).or_insert(HashRootSelection {
            root,
            leaf: table,
            ancestors,
            available_leaves: 0,
            whole_tree_selected,
        });
        entry.available_leaves += u32::from(table.dump_filter.is_none());
    }
    roots
}

fn build_hash_root_copy(planned: &Planned, selection: &HashRootSelection<'_>) -> Result<CopyTable> {
    let name = &selection.root.name;
    if !selection.whole_tree_selected {
        // Discovery may only have the leaf and its direct parent's layout.
        // A partition has the root's column names for matching DELETE rules.
        return Ok(CopyTable {
            name: name.clone(),
            columns: selection
                .leaf
                .columns
                .iter()
                .map(|column| CopyColumn {
                    name: column.name.clone(),
                    generated: column.generated,
                })
                .collect(),
            ancestors: selection.ancestors.to_vec(),
            dump_filter: None,
            partition_root: None,
        });
    }
    let layout = planned
        .table_layouts
        .iter()
        .find(|layout| {
            layout.schema == name.schema().as_bytes() && layout.name == name.table().as_bytes()
        })
        .with_context(|| format!("Missing layout for hash partition root {name}"))?;
    let columns = layout
        .columns
        .iter()
        .map(|column| {
            Ok(CopyColumn {
                name: str::from_utf8(&column.name)?.to_owned(),
                generated: column.generated != 0,
            })
        })
        .collect::<Result<_>>()?;
    Ok(CopyTable {
        name: name.clone(),
        columns,
        ancestors: selection.ancestors.to_vec(),
        dump_filter: None,
        partition_root: Some(CopyPartitionRoot {
            name: name.clone(),
            selected_leaf_count: selection.root.selected_leaf_count,
        }),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracks_whether_the_hash_root_can_be_read_as_a_whole() {
        let root: QualifiedTable = "public.events".parse().unwrap();
        let ancestor: QualifiedTable = "public.outer_events".parse().unwrap();
        let mut leaves = ["public.events_0", "public.events_1"].map(|name| CopyTable {
            name: name.parse().unwrap(),
            columns: Vec::new(),
            ancestors: Vec::new(),
            dump_filter: None,
            partition_root: None,
        });
        for leaf in &mut leaves {
            leaf.ancestors = vec![root.clone(), ancestor.clone()];
            leaf.partition_root = Some(CopyPartitionRoot {
                name: root.clone(),
                selected_leaf_count: 2,
            });
        }

        let roots = selected_hash_roots(&leaves[..1], &[leaves[0].name.clone()]);
        assert!(!roots[&root].whole_tree_selected);
        assert_eq!(roots[&root].available_leaves, 1);
        for selection in [vec![], vec![root.clone()], vec![ancestor.clone()]] {
            let roots = selected_hash_roots(&leaves, &selection);
            assert_eq!(roots[&root].available_leaves, 2);
            assert!(roots[&root].whole_tree_selected);
            assert_eq!(roots[&root].ancestors, [ancestor.clone()]);
        }

        leaves[1].dump_filter = Some("WHERE id > 0".into());
        let roots = selected_hash_roots(&leaves, &[]);
        assert_eq!(roots[&root].available_leaves, 1);
        assert_eq!(roots[&root].root.selected_leaf_count, 2);
    }
}
