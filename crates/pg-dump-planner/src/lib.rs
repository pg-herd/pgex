mod plan;
mod selection;
mod table_layout;
pub use plan::{SchemaAction, SchemaPlan};
pub use table_layout::{
    PartitionMember, SourceColumnLayout, SourceCopyTable, SourcePartitionRoot, SourceRelation,
    SourceTableLayout,
};

use std::{
    collections::HashSet,
    ffi::{CString, c_char, c_void},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, prost::Enumeration)]
#[repr(i32)]
pub enum Profile {
    /// Match pg_dump --schema-only, including its table selection semantics.
    SchemaOnly = 0,
    Clone = 1,
    /// Include recorded schema prerequisites of selected tables.
    CloneSchemaOnly = 2,
    /// Discover and lock tables for row transfer without generating schema actions.
    TablesOnly = 3,
}

#[repr(C)]
struct Settings {
    standby: bool,
    full: bool,
    select_dependencies: bool,
    tables_only: bool,
    lock_wait_timeout_ms: u32,
    transaction_timeout_ms: u32,
    idle_in_transaction_timeout_ms: u32,
    client_connection_check_interval_ms: u32,
    selected: *const SelectedTable,
    selected_count: usize,
}

pub struct TransactionOptions {
    pub transaction_ms: u32,
    pub idle_in_transaction_ms: u32,
    pub client_connection_check_interval_ms: u32,
}

#[repr(C)]
struct SelectedTable {
    schema: *const c_char,
    name: *const c_char,
}

pub struct NativePlan {
    pub actions: SchemaPlan,
    pub table_layouts: Vec<SourceTableLayout>,
    pub copy_tables: Vec<SourceCopyTable>,
    pub partition_members: Vec<PartitionMember>,
    pub relations: Vec<SourceRelation>,
    pub selected_table_oids: HashSet<u32>,
    pub discovery_start: u64,
    pub sort_start: u64,
    pub actions_start: u64,
}

/// # Safety
/// Call exactly once inside a disposable planner process. Upstream can exit.
/// The connection must be live, outside a transaction and exclusively borrowed
/// through this call. The planner starts a transaction and leaves it open.
pub unsafe fn discover_and_plan_schema(
    standby: bool,
    profile: Profile,
    selected: &[(CString, CString)],
    connection: std::ptr::NonNull<pq_sys::PGconn>,
    transaction: TransactionOptions,
    lock_wait_timeout_ms: u32,
) -> NativePlan {
    unsafe extern "C" {
        fn pgex_discover_and_plan_schema(
            settings: *const Settings,
            connection: *mut pq_sys::PGconn,
            ctx: *mut c_void,
            receive: unsafe extern "C" fn(*mut c_void, *const plan::EntryView),
            record: unsafe extern "C" fn(*mut c_void, *const selection::ObjectLinks, i32),
            receive_table_layout: unsafe extern "C" fn(
                *mut c_void,
                *const table_layout::TableLayoutView,
            ),
            receive_copy: unsafe extern "C" fn(*mut c_void, u32, *const c_char),
            receive_selected_table: unsafe extern "C" fn(*mut c_void, u32),
            receive_partition_member: unsafe extern "C" fn(
                *mut c_void,
                u32,
                u32,
                *const c_char,
                *const c_char,
                bool,
                bool,
            ),
            receive_relation_identity: unsafe extern "C" fn(
                *mut c_void,
                u32,
                *const c_char,
                *const c_char,
                c_char,
            ),
            discovery_start: *mut u64,
            sort_start: *mut u64,
            actions_start: *mut u64,
        );
    }
    let mut seen = HashSet::new();
    let selected: Vec<_> = selected
        .iter()
        .filter(|table| seen.insert(*table))
        .map(|(schema, name)| SelectedTable {
            schema: schema.as_ptr(),
            name: name.as_ptr(),
        })
        .collect();
    let settings = Settings {
        standby,
        full: profile == Profile::Clone,
        select_dependencies: matches!(profile, Profile::Clone | Profile::CloneSchemaOnly),
        tables_only: profile == Profile::TablesOnly,
        lock_wait_timeout_ms,
        transaction_timeout_ms: transaction.transaction_ms,
        idle_in_transaction_timeout_ms: transaction.idle_in_transaction_ms,
        client_connection_check_interval_ms: transaction.client_connection_check_interval_ms,
        selected: selected.as_ptr(),
        selected_count: selected.len(),
    };
    let mut archive = selection::Archive::default();
    let (mut discovery_start, mut sort_start, mut actions_start) = (0, 0, 0);
    unsafe {
        pgex_discover_and_plan_schema(
            &settings,
            connection.as_ptr(),
            (&raw mut archive).cast(),
            plan::receive,
            selection::record,
            table_layout::receive_table_layout,
            table_layout::receive_copy,
            selection::receive_selected_table,
            table_layout::receive_partition_member,
            table_layout::receive_relation_identity,
            &raw mut discovery_start,
            &raw mut sort_start,
            &raw mut actions_start,
        )
    };
    if settings.select_dependencies {
        archive.select_tables();
    }
    NativePlan {
        actions: archive.plan,
        table_layouts: archive.table_layouts,
        copy_tables: archive.copy_tables,
        partition_members: archive.partition_members,
        relations: archive.relations,
        selected_table_oids: archive.selected_tables,
        discovery_start,
        sort_start,
        actions_start,
    }
}
