use pg_dump_planner::{SchemaPlan, SourceCopyTable, SourceRelation, SourceTableLayout};

use crate::table::QualifiedTable;

use super::timing::PlannerTiming;

pub struct Planned {
    pub actions: SchemaPlan,
    /// Ordinary and partitioned tables inspected during discovery.
    pub table_layouts: Vec<SourceTableLayout>,
    pub copy_tables: Vec<SourceCopyTable>,
    pub(super) matched_relations: Vec<SourceRelation>,
    pub timing: PlannerTiming,
    /// Source backend holding the exported snapshot and table locks.
    pub backend_pid: i32,
    pub standby: bool,
    #[allow(dead_code)] // Consumed by the sync COPY catalog.
    pub(super) selected: Vec<QualifiedTable>,
}
