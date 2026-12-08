use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};

use anyhow::{Context, Result};

use crate::table::QualifiedTable;

use super::Planned;

#[derive(Debug, Eq, PartialEq)]
pub struct CopyCatalog {
    pub tables: Vec<CopyTable>,
    /// Selected names that may receive filters even when they have no COPY entry.
    pub filter_tables: Vec<QualifiedTable>,
}

#[derive(Debug, Eq, PartialEq)]
pub struct CopyTable {
    pub name: QualifiedTable,
    pub columns: Vec<CopyColumn>,
    /// Closest ancestors first, for applying a filter set on a selected root.
    pub ancestors: Vec<QualifiedTable>,
    /// Complete WHERE clause supplied by pg_dump for an extension configuration table.
    pub extension_config_filter: Option<String>,
    pub partition_root: Option<CopyPartitionRoot>,
}

#[derive(Debug, Eq, PartialEq)]
pub struct CopyPartitionRoot {
    pub copy_to_partition_root: bool,
    pub name: QualifiedTable,
    pub selected_leaf_count: u32,
}

#[derive(Debug, Eq, PartialEq)]
pub struct CopyColumn {
    pub name: String,
    pub generated: bool,
}

impl Planned {
    /// Join pg_dump's COPY entries to the table layouts returned by discovery.
    pub fn copy_catalog(&self) -> Result<CopyCatalog> {
        let layouts: HashMap<_, _> = self
            .table_layouts
            .iter()
            .map(|table| {
                Ok((
                    table.relation_oid,
                    (
                        table,
                        QualifiedTable::from_catalog(
                            str::from_utf8(&table.schema)?.to_owned(),
                            str::from_utf8(&table.name)?.to_owned(),
                        ),
                    ),
                ))
            })
            .collect::<Result<_>>()?;
        let mut tables = Vec::with_capacity(self.copy_tables.len());
        for job in &self.copy_tables {
            let (layout, name) = layouts.get(&job.relation_oid).with_context(|| {
                format!("Missing layout for COPY table OID {}", job.relation_oid)
            })?;
            let mut ancestors = Vec::new();
            let mut seen = HashSet::new();
            let mut pending: VecDeque<_> = layout.parent_oids.iter().copied().collect();
            while let Some(oid) = pending.pop_front() {
                if oid != job.relation_oid
                    && seen.insert(oid)
                    && let Some((parent, name)) = layouts.get(&oid)
                {
                    ancestors.push(name.clone());
                    pending.extend(parent.parent_oids.iter().copied());
                }
            }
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
            let partition_root = job
                .partition_root
                .as_ref()
                .map(|root| {
                    Ok::<_, anyhow::Error>(CopyPartitionRoot {
                        copy_to_partition_root: root.copy_to_partition_root,
                        name: QualifiedTable::from_catalog(
                            str::from_utf8(&root.schema)?.to_owned(),
                            str::from_utf8(&root.name)?.to_owned(),
                        ),
                        selected_leaf_count: root.selected_leaf_count,
                    })
                })
                .transpose()?;
            if let Some(root) = &partition_root
                && !ancestors.contains(&root.name)
            {
                ancestors.push(root.name.clone());
            }
            tables.push(CopyTable {
                name: name.clone(),
                columns,
                ancestors,
                partition_root,
                extension_config_filter: job
                    .extension_config_filter
                    .as_deref()
                    .map(str::from_utf8)
                    .transpose()?
                    .map(str::to_owned),
            });
        }
        // Keep filters valid on selected roots and standby-skipped tables.
        // Only copy_tables determines which relations get a COPY job.
        let filter_tables = if self.selected.is_empty() {
            layouts
                .values()
                .filter(|(layout, _)| {
                    layout.relation_kind == u32::from(b'p')
                        || (self.standby && layout.relation_persistence == u32::from(b'u'))
                })
                .map(|(_, name)| name)
                .chain(
                    tables
                        .iter()
                        .filter_map(|table| table.partition_root.as_ref().map(|root| &root.name)),
                )
                .collect::<BTreeSet<_>>()
                .into_iter()
                .cloned()
                .collect()
        } else {
            self.selected.clone()
        };
        tables.sort_unstable_by(|left, right| left.name.cmp(&right.name));
        Ok(CopyCatalog {
            tables,
            filter_tables,
        })
    }
}
