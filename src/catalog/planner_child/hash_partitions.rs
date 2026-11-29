use std::collections::{HashMap, HashSet};

use anyhow::{Context, Result, ensure};
use pg_dump_planner::{NativePlan, PartitionMember, SourcePartitionRoot};

use crate::connection::{Row, Session};

pub(super) async fn prepare_hash_partition_copies(
    source: &Session,
    plan: &mut NativePlan,
) -> Result<()> {
    if plan.partition_members.is_empty() {
        return Ok(());
    }

    let hash_tables = source
        .client()
        .query(
            "SELECT partrelid FROM pg_catalog.pg_partitioned_table WHERE partstrat = 'h'",
            &[],
        )
        .await
        .context("Read hash-partitioned tables")?
        .iter()
        .map(|row| row.try_get::<u32, _>(0))
        .collect::<Result<HashSet<_>, _>>()?;
    if hash_tables.is_empty() {
        return Ok(());
    }

    let members: HashMap<_, _> = plan
        .partition_members
        .iter()
        .map(|table| (table.relation_oid, table))
        .collect();
    for oid in &hash_tables {
        ensure!(
            members.contains_key(oid),
            "Hash partitioned table with OID {oid} is missing from the inventory"
        );
    }

    let mut roots = HashMap::new();
    let mut selected_leaf_counts = HashMap::new();
    for member in plan
        .partition_members
        .iter()
        .filter(|member| member.is_leaf)
    {
        if (plan.selected_table_oids.is_empty()
            || plan.selected_table_oids.contains(&member.relation_oid))
            && let Some(root) = hash_ancestor(member, &members, &hash_tables)?
        {
            roots.insert(member.relation_oid, root);
            *selected_leaf_counts.entry(root).or_insert(0_u32) += 1;
        }
    }
    for entry in &mut plan.copy_tables {
        if let Some(root) = roots.get(&entry.relation_oid) {
            let table = members[root];
            entry.partition_root = Some(SourcePartitionRoot {
                selected_leaf_count: selected_leaf_counts[root],
                schema: table.schema.clone(),
                name: table.name.clone(),
            });
        }
    }
    Ok(())
}

fn hash_ancestor(
    member: &PartitionMember,
    members: &HashMap<u32, &PartitionMember>,
    hash_tables: &HashSet<u32>,
) -> Result<Option<u32>> {
    let mut root = None;
    let mut parent = member.parent_oid;
    let mut visited = HashSet::new();
    while let Some(oid) = parent {
        ensure!(
            oid != member.relation_oid && visited.insert(oid),
            "Cycle in the source partition inventory at relation OID {oid}"
        );
        if hash_tables.contains(&oid) {
            root = Some(oid);
        }
        parent = members
            .get(&oid)
            .with_context(|| format!("Missing partition parent OID {oid}"))?
            .parent_oid;
    }
    Ok(root)
}
