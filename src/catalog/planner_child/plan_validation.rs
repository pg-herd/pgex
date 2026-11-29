use std::collections::HashMap;

use anyhow::{Result, bail, ensure};

use crate::table::QualifiedTable;

use super::plan::Planned;

impl Planned {
    /// Check that the reply contains every explicitly requested table.
    pub fn validate_selected_tables(&self, selected: &[QualifiedTable]) -> Result<()> {
        let relation_kinds: HashMap<_, _> = self
            .matched_relations
            .iter()
            .map(|relation| {
                (
                    (relation.schema.as_slice(), relation.name.as_slice()),
                    relation.relation_kind,
                )
            })
            .collect();
        for table in selected {
            let key = (table.schema().as_bytes(), table.table().as_bytes());
            let Some(&kind) = relation_kinds.get(&key) else {
                bail!(
                    "No table layout found for {}.{}",
                    table.schema(),
                    table.table()
                );
            };
            ensure!(
                kind == u32::from(b'r') || kind == u32::from(b'p'),
                "Selected source relation {table} is not a plain or partitioned table"
            );
        }
        Ok(())
    }
}
