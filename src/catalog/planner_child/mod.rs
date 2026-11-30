//! A one-shot PostgreSQL planner that owns the source snapshot and table locks.

mod child;
mod copy_layout;
mod hash_partitions;
mod lease;
mod plan;
mod plan_validation;
mod process;
mod protocol;
mod timing;

pub use child::run;
pub use copy_layout::{CopyCatalog, CopyColumn, CopyPartitionRoot, CopyTable};
pub use lease::CloneSourceLease;
pub use pg_dump_planner::{
    Profile, SchemaAction, SchemaPlan, SourceColumnLayout, SourceTableLayout,
};
pub use plan::Planned;
pub use process::{PLANNER_CHILD_FLAG, PlannerChild};
pub use timing::PlannerTiming;
