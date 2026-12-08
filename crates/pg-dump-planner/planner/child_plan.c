/* One invocation in the private pgex planner child on a Rust-owned connection. */
#include "postgres_fe.h"
#include <time.h>
#include "common/logging.h"
#include "pg_backup_archiver.h"
#include "fe_utils/string_utils.h"

typedef struct {
    const char *schema;
    const char *name;
} PgexSelectedTable;

typedef struct {
    bool standby, full, select_dependencies, tables_only;
    uint32_t lock_wait_timeout_ms;
    uint32_t transaction_timeout_ms;
    uint32_t idle_in_transaction_timeout_ms;
    uint32_t client_connection_check_interval_ms;
    const PgexSelectedTable *selected;
    size_t selected_count;
} PgexSettings;

#define main pgex_unused_dump_main
#include "pg_dump.c"
#undef main
#include "plan_entry.h"
#include "selection.h"
#include "table_layout.h"

extern int pgex_restore_pass(TocEntry *te);

static void lock_extension_configuration_tables(Archive *fout,
                                                const SimpleOidList *selection,
                                                bool has_selection)
{
    if (has_selection && selection->head == NULL)
        return;

    PGresult *tables = ExecuteSqlQuery(fout,
        "SELECT c.oid, n.nspname, c.relname, c.relpersistence "
        "FROM pg_catalog.pg_class c "
        "JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace "
        "WHERE c.relkind = 'r' AND EXISTS ("
        "SELECT 1 FROM pg_catalog.pg_extension e WHERE c.oid = ANY (e.extconfig)) "
        "ORDER BY c.oid", PGRES_TUPLES_OK);
    PQExpBuffer locks = createPQExpBuffer();
    for (int i = 0; i < PQntuples(tables); i++) {
        Oid oid = atooid(PQgetvalue(tables, i, 0));
        if (has_selection && !simple_oid_list_member(selection, oid))
            continue;
        if (fout->dopt->no_unlogged_table_data &&
            PQgetvalue(tables, i, 3)[0] == RELPERSISTENCE_UNLOGGED)
            continue;
        const char *name = fmtQualifiedId(PQgetvalue(tables, i, 1),
                                          PQgetvalue(tables, i, 2));
        appendPQExpBuffer(locks, "%sONLY %s",
                          locks->len == 0 ? "LOCK TABLE " : ", ", name);
    }
    if (locks->len != 0) {
        appendPQExpBufferStr(locks, " IN ACCESS SHARE MODE");
        ExecuteSqlStatement(fout, locks->data);
    }
    destroyPQExpBuffer(locks);
    PQclear(tables);
}

static void emit_entry(PgexReceiveEntry receive, void *context, const TocEntry *te, int section)
{
    PgexPlanEntry entry = {
        .id = te->dumpId, .section = te->section,
        .effective_section = section, .restore_pass = pgex_restore_pass((TocEntry *) te),
        .catalog_table = te->catalogId.tableoid, .catalog_oid = te->catalogId.oid,
        .tag = te->tag, .description = te->desc, .definition = te->defn,
        .drop_stmt = te->dropStmt, .copy_stmt = te->copyStmt,
        .namespace_name = te->namespace, .owner = te->owner, .tablespace = te->tablespace,
        .tableam = te->tableam, .dependencies = te->dependencies,
        .dependency_count = te->nDeps, .relkind = te->relkind
    };
    receive(context, &entry);
}

static void emit_table_layout(PgexReceiveTableLayout receive, void *context, const TableInfo *table)
{
    PgexColumnLayout *columns = NULL;
    size_t count = 0;
    Oid *parents = NULL;

    if (table->numParents > 0) {
        parents = pg_malloc_array(Oid, table->numParents);
        for (int i = 0; i < table->numParents; i++)
            parents[i] = table->parents[i]->dobj.catId.oid;
    }
    if (table->numatts > 0)
        columns = pg_malloc_array(PgexColumnLayout, table->numatts);
    for (int i = 0; i < table->numatts; i++) {
        if (table->attisdropped[i])
            continue;
        columns[count++] = (PgexColumnLayout) {
            .name = table->attnames[i],
            .formatted_type = table->atttypnames[i],
            .expression = table->attrdefs[i] ? table->attrdefs[i]->adef_expr : NULL,
            .number = i + 1,
            .collation_oid = table->attcollation[i],
            .identity = table->attidentity[i],
            .generated = table->attgenerated[i],
            .not_null = table->notnull_constrs[i] != NULL || table->notnull_invalid[i],
        };
    }
    PgexTableLayout layout = {
        .schema = table->dobj.namespace->dobj.name,
        .name = table->dobj.name,
        .columns = columns,
        .column_count = count,
        .parent_oids = parents,
        .parent_count = table->numParents,
        .relation_oid = table->dobj.catId.oid,
        .relation_kind = table->relkind,
        .relation_persistence = table->relpersistence,
    };
    receive(context, &layout);
    pg_free(columns);
    pg_free(parents);
}

/* CLOCK_MONOTONIC is shared by the parent and child on this host. */
static uint64_t monotonic_ns(void)
{
    struct timespec now;
    if (clock_gettime(CLOCK_MONOTONIC, &now) != 0)
        pg_fatal("could not read monotonic clock: %m");
    return (uint64_t) now.tv_sec * UINT64_C(1000000000) + now.tv_nsec;
}

typedef void (*PgexReceiveSelectedTable)(void *, Oid);

static void emit_discovery_results(void *context, const TableInfo *tables, int num_tables,
                                   const SimpleOidList *selection, bool has_selection,
                                   bool dump_data, PgexReceiveTableLayout receive_table_layout,
                                   PgexReceiveCopyTable receive_copy,
                                   PgexReceiveSelectedTable receive_selected_table,
                                   PgexReceivePartitionMember receive_partition_member,
                                   PgexReceiveRelationIdentity receive_relation_identity)
{
    for (const SimpleOidListCell *cell = selection->head; cell; cell = cell->next)
        receive_selected_table(context, cell->val);
    for (int i = 0; i < num_tables; i++) {
        const TableInfo *table = &tables[i];
        if (has_selection)
            receive_relation_identity(context, table->dobj.catId.oid,
                                      table->dobj.namespace->dobj.name,
                                      table->dobj.name, table->relkind);
        if (table->interesting &&
            (table->relkind == RELKIND_RELATION || table->relkind == RELKIND_PARTITIONED_TABLE))
            emit_table_layout(receive_table_layout, context, table);
        if (dump_data && (table->ispartition || table->relkind == RELKIND_PARTITIONED_TABLE)) {
            Assert(!table->ispartition || table->numParents == 1);
            Oid parent_oid = table->ispartition ? table->parents[0]->dobj.catId.oid : InvalidOid;
            receive_partition_member(context, table->dobj.catId.oid, parent_oid,
                                     table->dobj.namespace->dobj.name, table->dobj.name,
                                     table->relkind != RELKIND_PARTITIONED_TABLE,
                                     table->unsafe_partitions);
        }
        if (dump_data && table->relkind == RELKIND_RELATION &&
            table->dataObj && table->dataObj->dobj.objType == DO_TABLE_DATA)
            receive_copy(context, table->dobj.catId.oid, table->dataObj->filtercond);
    }
}

void pgex_discover_and_plan_schema(const PgexSettings *settings, PGconn *connection,
                                  void *context, PgexReceiveEntry receive, PgexRecordObject record,
                                  PgexReceiveTableLayout receive_table_layout,
                                  PgexReceiveCopyTable receive_copy,
                                  PgexReceiveSelectedTable receive_selected_table,
                                  PgexReceivePartitionMember receive_partition_member,
                                  PgexReceiveRelationIdentity receive_relation_identity,
                                  uint64_t *discovery_start,
                                  uint64_t *sort_start, uint64_t *actions_start)
{
    bool full = settings->full;
    progname = "pgex";
    pg_logging_init(progname);
    pg_logging_set_level(PG_LOG_WARNING);
    ArchiveHandle archive = {0};
    archive.connection = connection;
    Archive *fout = &archive.public;
    DumpOptions dopt;
    InitDumpOptions(&dopt);
    dopt.dumpData = full || settings->tables_only;
    bool filter_clone = settings->select_dependencies && settings->selected_count > 0;
    dopt.include_everything = settings->select_dependencies || settings->selected_count == 0;
    dopt.outputLOs = full && dopt.include_everything;
    dopt.outputCreateDB = true;
    archive.mode = archModeWrite;
    archive.format = archCustom;
    archive.version = K_VERS_SELF;
    TocEntry head = {0};
    archive.toc = head.prev = head.next = &head;
    fout->numWorkers = 1;
    fout->minRemoteVersion = 90200;
    fout->maxRemoteVersion = INT_MAX;
    SetArchiveOptions(fout, &dopt, NULL);
    fout->remoteVersion = PQserverVersion(connection);
    fout->remoteVersionStr = pg_strdup(PQparameterStatus(connection, "server_version"));
    archive.archiveRemoteVersion = fout->remoteVersionStr;
    fout->isStandby = settings->standby;
    setup_connection(fout, NULL, NULL, NULL);
    /* pg_dump clears these settings before starting the transaction. */
    if (settings->transaction_timeout_ms) {
        if (fout->remoteVersion < 170000)
            pg_fatal("nonzero transaction timeout requires PostgreSQL 17+");
        char *query = psprintf("SET LOCAL transaction_timeout = %u",
                               settings->transaction_timeout_ms);
        ExecuteSqlStatement(fout, query);
        pg_free(query);
    }
    if (settings->idle_in_transaction_timeout_ms) {
        if (fout->remoteVersion < 90600)
            pg_fatal("nonzero idle transaction timeout requires PostgreSQL 9.6+");
        char *query = psprintf("SET LOCAL idle_in_transaction_session_timeout = %u",
                               settings->idle_in_transaction_timeout_ms);
        ExecuteSqlStatement(fout, query);
        pg_free(query);
    }
    if (fout->remoteVersion >= 140000) {
        char *query = psprintf("SET LOCAL client_connection_check_interval = %u",
                               settings->client_connection_check_interval_ms);
        ExecuteSqlStatement(fout, query);
        pg_free(query);
    }
    /* setup_connection resets lock_timeout. Apply the limit for this transaction. */
    if (settings->lock_wait_timeout_ms) {
        char *query = psprintf("SET LOCAL lock_timeout = %u", settings->lock_wait_timeout_ms);
        ExecuteSqlStatement(fout, query);
        pg_free(query);
    }
    if (fout->isStandby)
        dopt.no_unlogged_table_data = true;
    g_last_builtin_oid = FirstNormalObjectId - 1;
    *discovery_start = monotonic_ns();
    SimpleOidList clone_selection = {0};
    SimpleOidList *selection = filter_clone ? &clone_selection : &table_include_oids;
    if (settings->selected_count > 0) {
        SimpleStringList patterns = {0};
        for (size_t i = 0; i < settings->selected_count; i++) {
            const PgexSelectedTable *table = &settings->selected[i];
            simple_string_list_append(&patterns, fmtQualifiedId(table->schema, table->name));
        }
        /* Clone needs the full inventory to discover schema prerequisites. */
        /* The parent validates which explicitly requested names matched. */
        expand_table_name_patterns(fout, &patterns, selection, false,
                                   filter_clone || settings->tables_only);
        simple_string_list_destroy(&patterns);
    }
    collectRoleNames(fout);
    /* pg_dump adds extension configuration data after its initial lock batch. */
    if (dopt.dumpData)
        lock_extension_configuration_tables(fout, selection, settings->selected_count > 0);
    int numTables, numObjs;
    TableInfo *tables = getSchemaData(fout, &numTables);
    if (dopt.dumpData)
        getTableData(&dopt, tables, numTables, 0);
    emit_discovery_results(context, tables, numTables, selection,
                           settings->selected_count > 0, dopt.dumpData,
                           receive_table_layout, receive_copy, receive_selected_table,
                           receive_partition_member, receive_relation_identity);
    simple_oid_list_destroy(&clone_selection);
    if (settings->tables_only) {
        *sort_start = *actions_start = monotonic_ns();
        return;
    }
    if (full) {
        buildMatViewRefreshDependencies(fout);
        if (dopt.outputLOs)
            getLOs(fout);
    }
    getDependencies(fout);
    getAdditionalACLs(fout);
    collectComments(fout);
    collectSecLabels(fout);
    collectSequences(fout);
    *sort_start = monotonic_ns();
    DumpableObject *boundaries = createBoundaryObjects();
    DumpableObject **objects;
    getDumpableObjects(&objects, &numObjs);
    addBoundaryDependencies(objects, numObjs, boundaries);
    sortDumpableObjectsByTypeName(objects, numObjs);
    sortDumpableObjects(objects, numObjs, boundaries[0].dumpId, boundaries[1].dumpId);
    *actions_start = monotonic_ns();
    dumpEncoding(fout);
    dumpStdStrings(fout);
    dumpSearchPath(fout);
    dumpDatabase(fout);
    if (filter_clone) {
        /* Entries emitted before the object loop are database/session setup. */
        PgexObjectLinks bootstrap = {0};
        for (TocEntry *te = head.next; te != &head; te = te->next)
            record(context, &bootstrap, te->dumpId);
    }
    for (int i = 0; i < numObjs; i++) {
        TocEntry *previous = head.prev;
        dumpDumpableObject(fout, objects[i]);
        if (filter_clone)
            record_object(record, context, objects[i], previous, head.prev);
    }
    RestoreOptions *ropt = NewRestoreOptions();
    ropt->dumpData = full;
    ropt->dumpStatistics = false;
    ropt->createDB = true;
    ropt->include_everything = dopt.include_everything;
    ropt->suppressDumpWarnings = true;
    SetArchiveOptions(fout, &dopt, ropt);
    ProcessArchiveRestoreOptions(fout);
    BuildArchiveDependencies(fout);
    teSection section = SECTION_PRE_DATA;
    for (TocEntry *te = head.next; te != &head; te = te->next) {
        if (!te->reqs) continue;
        if (te->section != SECTION_NONE) section = te->section;
        if (filter_clone || section != SECTION_DATA)
            emit_entry(receive, context, te, section);
    }
}
