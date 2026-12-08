#ifndef PGEX_TABLE_LAYOUT_H
#define PGEX_TABLE_LAYOUT_H
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

typedef struct {
    const char *name;
    const char *formatted_type;
    const char *expression;
    int number;
    uint32_t collation_oid;
    char identity;
    char generated;
    bool not_null;
} PgexColumnLayout;

/* The receiver copies this view before it returns. */
typedef struct {
    const char *schema;
    const char *name;
    const PgexColumnLayout *columns;
    size_t column_count;
    const uint32_t *parent_oids;
    size_t parent_count;
    uint32_t relation_oid;
    char relation_kind;
    char relation_persistence;
} PgexTableLayout;

typedef void (*PgexReceiveTableLayout)(void *, const PgexTableLayout *);
typedef void (*PgexReceiveCopyTable)(void *, uint32_t, const char *);
typedef void (*PgexReceiveRelationIdentity)(void *context, uint32_t relation_oid,
                                           const char *schema, const char *name,
                                           char relation_kind);
typedef void (*PgexReceivePartitionMember)(void *context, uint32_t relation_oid,
                                          uint32_t parent_oid, const char *schema,
                                          const char *name, bool is_leaf,
                                          bool unsafe_partitions);
#endif
