<div align="center">

![pgex](assets/pgex-logo.svg#gh-light-mode-only)![pgex](assets/pgex-logo-dark.svg#gh-dark-mode-only)

</div>

<div align="center">


Fast, snapshot-consistent PostgreSQL data transfers.<br/>
Transfer whole tables or filter rows with SQL.

[About](#about) · [Quick start](#quick-start) · [Install](#install) ·
[Config](#config) · [All options](#all-options) · [Build and contribute](CONTRIBUTING.md)

</div>

## About

Copy whole tables or select rows with SQL conditions. Save reusable settings in
YAML, supply parameters from the command line, and copy multiple tables in
parallel. By default, every source table is read from the same snapshot, so your
dataset reflects one point in time.

Use pgex to refresh a development database, prepare a test dataset, or copy a
selected slice of data into another PostgreSQL database.

- **Choose your data:** whole tables, a shared WHERE condition, or individual table filters.
- **Reuse your setup:** YAML configuration with explicit command-line changes.
- **Check inputs early:** SQL syntax and parameter validation with errors pointing to the condition.
- **Control the refresh:** replace matching rows, append rows, or truncate before copying.

## Quick start

The source and destination tables must already exist. Pgex copies rows; it does
not create schemas or synchronize sequence counters. Use PostgreSQL 14 or newer
with TLS enabled. Source credentials need permission to read the selected tables;
destination credentials need permission to read, insert, and delete their rows.

```sh
export PGEX_SOURCE_PASSWORD='source-password'
export PGEX_TARGET_PASSWORD='target-password'

pgex \
  --source 'postgresql://sync_user@source.example.com/app' \
  --target 'postgresql://sync_user@target.example.com/app' \
  --tables public.orders,public.order_items
```

This refreshes every row in the two destination tables. Selecting a partitioned
table includes its leaf partitions. Each leaf normally copies to the matching
destination partition. Hash partitions load through the destination root, where
PostgreSQL routes each row. Omit `--tables` to copy all eligible
tables and leaf partitions in non-system schemas. A successful run prints
`Sync complete.`

PostgreSQL checks incoming values against the destination columns during COPY. See
[Refresh behavior](#refresh-behavior) for transaction and failure behavior.

## Install

### Homebrew

On Apple Silicon Macs running macOS 15 or newer:

```sh
brew tap pg-herd/pgex https://github.com/pg-herd/pgex
brew trust --formula pg-herd/pgex/pgex
brew install pgex
```

The tap and formula trust are a one-time setup. Homebrew installs the required
PostgreSQL client library automatically. To update pgex later, run `brew update && brew upgrade pgex`.

### Linux

On Debian, Ubuntu, Fedora, openSUSE, Alpine, Arch Linux, and RHEL-compatible
systems, with `curl` installed:

```sh
curl -fsSL https://pg-herd.github.io/pgex/install.sh | sh
```

The installer detects your distribution, adds the signed package repository,
and installs pgex and its runtime libraries. It uses `sudo` when needed. Updates
then arrive through your normal package manager.

Installation is tested on Debian 12, Ubuntu 24.04, Fedora 45, Rocky Linux 9,
openSUSE Leap 16.0, openSUSE Tumbleweed, and Alpine 3.24 for x86-64 and ARM64, and
on Arch Linux for x86-64. RPM packages also target RHEL-compatible systems version 9
or newer, including RHEL, CentOS Stream, and AlmaLinux. APT and RPM packages require
glibc 2.34 or newer. APK packages require Alpine Linux 3.24 or newer. The installer reports unsupported
distributions or architectures before changing package configuration.

<details>
<summary>Manual APT setup (Debian and Ubuntu)</summary>

Add the pgex repository once:

```sh
sudo apt-get update
sudo apt-get install -y ca-certificates curl
sudo install -d -m0755 /etc/apt/keyrings
sudo curl -fsSLo /etc/apt/keyrings/pgex.asc https://pg-herd.github.io/pgex/apt/pgex.asc
sudo curl -fsSLo /etc/apt/sources.list.d/pgex.sources https://pg-herd.github.io/pgex/apt/pgex.sources
sudo apt-get update
sudo apt-get install pgex
```

To update, use `sudo apt-get update && sudo apt-get install --only-upgrade pgex`.
To remove pgex, use `sudo apt-get remove pgex`.

</details>

<details>
<summary>Manual RPM setup (Fedora and RHEL-compatible systems)</summary>

With `curl` installed, add the repository once:

```sh
sudo curl -fsSLo /etc/yum.repos.d/pgex.repo https://pg-herd.github.io/pgex/rpm/pgex.repo
sudo dnf install pgex
```

DNF verifies both the repository metadata and the packages. To update, use
`sudo dnf upgrade pgex`. To remove pgex, use `sudo dnf remove pgex`.

</details>

<details>
<summary>Manual APK setup (Alpine)</summary>

As root, add the repository and its signing key once:

```sh
apk add --no-cache ca-certificates curl
curl -fsSLo /etc/apk/keys/pgex.rsa.pub https://pg-herd.github.io/pgex/apk/pgex.rsa.pub
echo 'https://pg-herd.github.io/pgex/apk' >> /etc/apk/repositories
apk add --update-cache pgex
```

Packages are available for x86-64 and ARM64. APK verifies the repository and
package signatures. To update, use `apk upgrade --update-cache pgex`.
To remove pgex, use `apk del pgex`.

</details>

### openSUSE

Use the Linux installer above to add the signed RPM repository to Zypper. Use
`sudo zypper update pgex` for future updates and `sudo zypper remove pgex` to
remove pgex.

### Arch Linux

Use the Linux installer above. It adds the signed pgex repository to pacman and
runs a full system upgrade as part of the install. Run it in a terminal to review
the upgrade before confirming. Use `sudo pacman -Syu` for future updates and
`sudo pacman -R pgex` to remove pgex.

### Nix

With Nix's `nix-command` and `flakes` features enabled:

```sh
nix profile install github:pg-herd/pgex#pgex
```

Supported platforms are Linux x86-64, Linux ARM64, and Apple Silicon macOS 15 or
newer. Nix supplies the runtime libraries; no Rust compiler is needed.
To update, run `nix profile upgrade --refresh pgex`. To remove, run
`nix profile remove pgex`.

To run without installing:

```sh
nix run github:pg-herd/pgex -- --help
```

This installs directly from our flake; pgex is not yet in the nixpkgs catalog.
For NixOS or Home Manager, add `github:pg-herd/pgex` as a flake input and select
`inputs.pgex.packages.${pkgs.stdenv.hostPlatform.system}.pgex` in your package list.

### Docker

The image includes pgex and its runtime libraries, for Linux x86-64 and ARM64:

```sh
docker run --rm ghcr.io/pg-herd/pgex:latest --help
```

To use `pgex.yml` and any private CA files in your current directory, with the
password environment variables exported as in [Quick start](#quick-start):

```sh
docker run --rm \
  --user "$(id -u):$(id -g)" \
  --mount "type=bind,src=$PWD,dst=/config,readonly" \
  --workdir /config \
  --env PGEX_SOURCE_PASSWORD \
  --env PGEX_TARGET_PASSWORD \
  ghcr.io/pg-herd/pgex:latest --config pgex.yml
```

This Linux/macOS shell example uses your user ID so pgex can read private config
files without changing their permissions. Specify database usernames in the YAML
or connection URLs. CA file paths must refer to files inside the container.
For databases on a Docker network, add `--network NETWORK` and use their service
names as hostnames.

The image runs as the non-root `pgex` user by default. All normal pgex flags are
available after the image name. The `latest` tag follows the latest stable release.
To upgrade, pull the updated image, then repeat your `docker run` command:

```sh
docker pull ghcr.io/pg-herd/pgex:latest
```

To pin a specific release, replace `latest` with a version tag such as `0.1.1`.
To upgrade a pinned release, change that tag to the desired version.

### Download a release

Download the archive matching your platform from [GitHub Releases](https://github.com/pg-herd/pgex/releases),
extract it, and put the `pgex` executable on your PATH.

| Platform | Archive target | Required runtime packages |
| --- | --- | --- |
| macOS 15+ on Apple Silicon | `aarch64-apple-darwin` | Homebrew `libpq`: `brew install libpq`. |
| Linux x86-64 (glibc) | `x86_64-unknown-linux-gnu` | On Debian 12: `sudo apt-get install libgcc-s1 libpq5 ca-certificates`. |
| Linux ARM64 (glibc) | `aarch64-unknown-linux-gnu` | The same packages, for ARM64. |
| Alpine 3.24+ x86-64 | `x86_64-unknown-linux-musl` | `apk add --no-cache libgcc libpq ca-certificates`. |
| Alpine 3.24+ ARM64 | `aarch64-unknown-linux-musl` | The same packages, for ARM64. |

The GNU archives use Debian 12 as their baseline; the musl archives use Alpine 3.24.
Each archive includes `runtime-dependencies.txt` and the third-party license files
listed under [License](#license). To verify a download, place its
`.sha256` file alongside it and run `sha256sum -c <archive>.sha256` on Linux,
or `shasum -a 256 -c <archive>.sha256` on macOS. To upgrade a manual installation,
repeat the download and verification steps and replace the installed executable.

Run `pgex --help` to check the installation. For a source build, see
[Building and contributing](CONTRIBUTING.md).

## Config

### Connections and credentials

Both connections require verified TLS. For a private certificate authority, use
`--ca /path/to/source-ca.pem` and `--target-ca /path/to/target-ca.pem` independently.
Otherwise, pgex uses the system trust store. The hostname must match the server's
certificate; requesting a weaker TLS mode in a connection URL does not disable
verification.

The CLI accepts PostgreSQL URLs or libpq keyword/value connection strings. YAML
`connection.url` fields require a `postgresql://` or `postgres://` URL. Connection
URL options can specify host lists, paired ports, `hostaddr`, startup `options`,
`target_session_attrs`, TCP keepalives, and other native libpq settings. The
connection deadline is `connect_timeout` seconds, or 30 seconds when it is absent
or zero. Pgex enforces verified TLS and disables GSS encryption in favor of TLS.

For each side, the username is chosen in this order:

1. `--source-user` or `--target-user`.
2. YAML `source.connection.user` or `target.connection.user`.
3. The username in the resolved connection URL.
4. The operating-system username.

An omitted database name defaults to the resolved username. `PGUSER` and
`PGDATABASE` are ignored.

Passwords are resolved independently for the source and destination:

| Priority | Source | Destination |
| --- | --- | --- |
| 1 | `--source-password` | `--target-password` |
| 2 | YAML `source.connection.password` | YAML `target.connection.password` |
| 3 | `PGEX_SOURCE_PASSWORD` | `PGEX_TARGET_PASSWORD` |
| 4 | Password in the resolved source URL | Password in the resolved target URL |

Without a password, pgex attempts passwordless authentication. Ambient
`PGPASSWORD` and implicit password files do not supply credentials. In CI, provide
`PGEX_SOURCE_PASSWORD` and `PGEX_TARGET_PASSWORD` through your secret store.

### Filter rows

Give `--where` a SQL condition without the `WHERE` keyword. Use named parameters
for values:

```sh
pgex \
  --source 'postgresql://sync_user@source.example.com/app' \
  --target 'postgresql://sync_user@target.example.com/app' \
  --tables public.orders \
  --where 'tenant_id = ANY({{tenants:bigint[]}}) AND created_at >= {{since:date}}' \
  --param tenants=42,43 \
  --param since=2026-01-01
```

By default, the same condition selects source rows and destination rows to delete.
Rows outside that condition remain in the destination. Set `target.delete_where`
on a table in `copy_rules` to give it a different destination deletion condition.

Conditions can contain subqueries and PostgreSQL functions. SQL syntax and
parameter values are checked before connecting. PostgreSQL checks referenced
objects and SQL type compatibility when it executes the condition.

#### Parameters

A placeholder is `{{name}}` or `{{name:type}}`. Names start with an ASCII letter or
underscore and contain only ASCII letters, digits, and underscores. Names and type
annotations are case-sensitive. Placeholders are recognized outside SQL strings,
quoted identifiers, and comments; braces inside those stay literal text. A
placeholder supplies a value, not a table name, column name, or SQL fragment.

| Type | Example value | Accepted form |
| --- | --- | --- |
| `text` (also the default when omitted) | `hello` | Text. |
| `integer` | `42` | Signed 32-bit integer. |
| `bigint` | `42` | Signed 64-bit integer. |
| `boolean` | `true` | `true` or `false`. |
| `date` | `2026-01-01` | Valid `YYYY-MM-DD` date, years 0001–9999. |
| `integer[]` | `1,2,3` | Nonempty comma-separated list of 32-bit integers. |
| `bigint[]` | `1,2,3` | Nonempty comma-separated list of 64-bit integers. |

An untyped placeholder is text; declare a type or use an explicit SQL cast when
another type is needed. One named value can appear multiple times, with different
types at different occurrences, provided it is valid for every occurrence.

Supply values through repeatable `--param NAME=VALUE` arguments or a YAML `params`
map. YAML parameter values must be strings: quote numbers, booleans, dates, and
array values. CLI values replace YAML values with the same name. Missing, invalid,
duplicate, or unused parameter values are errors. NUL characters are rejected.

### YAML configuration

Run a saved configuration with:

```sh
pgex --config pgex.yml
```

List each source table once in `copy_rules.tables`. Its `where` selects source
rows, and its optional `target.delete_where` selects destination rows to delete.
A bare table name uses the shared rules.

```yaml
copy_rules:
  tables:
    - public.orders:
        where: "status = 'paid' AND tenant_id = {{tenant:bigint}}"
        target:
          delete_where: "tenant_id = {{tenant:bigint}}"
    - public.customers:
        has_column: active
        where: "active AND tenant_id = {{tenant:bigint}}"
    - public.products
    - public.inventory
  table_rules:
    - has_column: tenant_id
      where: "tenant_id = {{tenant:bigint}}"
  where: "updated_at >= {{since:date}}"
params:
  tenant: "42"
  since: "2026-01-01"
```

Here `products` has a `tenant_id` column. Pgex copies tenant 42's products,
including older ones. The `inventory` table has no `tenant_id`, so pgex copies
only inventory rows updated on or after January 1, 2026. The inline `where`
for `customers` copies active customers of tenant 42 when the `active` column exists.

Omit `tables` to select every discoverable source table. In that mode,
`table_filters` can give individual tables source or destination conditions while the others
are still selected. See the [all-tables example](examples/all-tables.yml).

The [complete configuration](examples/pgex.yml) includes source and destination
connections, session settings, snapshot timeouts, table and column filters,
destination deletes, transfer settings, and parameters. In that example pgex deletes
all destination orders for one tenant, then copies only that tenant's paid orders.
Customers use the same condition for COPY and DELETE.

Unknown YAML fields are rejected. File paths, including `ca_file`, are relative
to the current working directory. Explicit table names use simple `schema.table`
identifiers; an explicit table list must be nonempty and contain no duplicates.
Omitting the list enables discovery, including catalog names requiring SQL quoting.
If present, `copy_rules` must be a mapping and `tables` must be a nonempty list.

#### Which settings win?

Explicit CLI settings take precedence over the corresponding YAML fields; omitted
CLI settings leave YAML values intact. Defaults apply only after both inputs are
combined. `--tables` replaces the YAML table list. Pgex keeps the YAML row and
delete conditions for the selected tables and skips those for other tables. Credentials remain distinct
fields: changing a URL does not discard a separately configured username or password.

For example:

```sh
pgex --config pgex.yml \
  --param tenant=99 \
  --target-parallel-transfers 4 \
  --target-skip-delete=false
```

This changes the tenant value and worker count and explicitly disables append mode.

For each source table, pgex chooses one configured condition in this order:

1. The table's own `where`, written inline in `tables` or under `table_filters`.
   If it includes `has_column`, the named source column must exist for this
   condition to apply. An implicitly selected partition can use its closest
   applicable partition parent rule. Specifying both forms for the same table is an error.
2. The first matching `copy_rules.table_rules` entry, in YAML order.
3. The shared `copy_rules.where` condition.
4. No condition, selecting all rows.

Conditions are chosen, not combined. **CLI `--where` replaces only the shared
condition:** table-specific filters and matching column rules still take priority.
The column rule matches an exact, case-sensitive column name. Supply a nonempty YAML
string for `has_column`. Without a CLI table override, filters for tables outside
the selected set are rejected.

An explicit `target.delete_where` applies only to the destination, independently
of `has_column`. It can also be the table's only setting. When it is omitted,
DELETE uses an applicable partition parent override or the effective source
condition. Use unqualified column names in inherited partition rules.
`skip_delete` skips deletion, while `truncate` replaces it with whole-table
truncation and takes priority over `skip_delete`.

For a hash partition, a leaf's `where` filters source COPY only. Pgex rejects
`target.delete_where` on a hash leaf. Set it on the partition root to control
DELETE. Without it, DELETE uses the root's effective source condition. When
only some leaves are selected, pgex still runs one DELETE at the destination
root and copies only the selected source leaves. PostgreSQL routes those rows
to the destination partitions. Without an effective DELETE condition, the
DELETE clears the whole destination tree.

Every YAML condition is syntax-checked when the file is loaded, even if a CLI
setting will replace it. Parameter values are checked for all conditions retained
after merging, including rules that might not match a table in this run.
YAML parameter values used only by tables omitted through `--tables` may stay in the file.

#### Extension configuration tables

Some extensions install initial rows in configuration tables that also hold
user-added rows. An extension can give pg_dump a filter that selects only the
rows to copy. Pgex combines that filter with any configured source condition.

During a delete-and-copy refresh, pgex skips a table with an active extension
filter unless it has an explicit destination `delete_where` condition. Pgex
reports the skip and continues with the other tables. An explicit delete
condition applies as written and can delete rows installed by the extension.
`--target-skip-delete` appends the filtered rows. `--target-truncate` skips
tables with an active extension filter because it clears the whole table.
When an active extension filter would cause pgex to skip a selected hash leaf,
pgex skips DELETE for the whole tree and omits its COPY jobs. TRUNCATE fails
before writing in that case.

Use `--ignore-extension-config-dump-filter` or set
`copy_rules.ignore_extension_config_dump_filter: true` to ignore the
extension's filter for selected tables. This allows copying extension-installed
rows. Configured source and destination filters still apply.

## Refresh behavior

### Snapshots and locks

The default `shared` snapshot reads all source tables from one point in time.
With `per-statement`, each source COPY sees its own snapshot and different tables
can reflect different commits. The planner child discovers the source tables
with pg_dump and holds their `ACCESS SHARE` locks until the last source COPY
finishes. On a physical standby, sync skips unlogged tables.

Set `--source-lock-wait-timeout-ms` or `source.lock_wait_timeout_ms` to bound
each lock wait throughout source schema discovery. PostgreSQL applies the limit
to each lock request, including locks needed by later catalog queries.
The default `0` disables this timeout.

Before a worker changes the destination for a table, it requests `ACCESS SHARE
NOWAIT` on the same source relations that COPY reads. If conflicting DDL is already
queued, pgex reports the table and fails the job. Once acquired, the lock lasts
until the worker’s source transaction ends.

Destination table read locks are enabled by default. Use `--no-target-locks` to
skip those destination locks. Avoid schema changes during an unlocked transfer
and concurrent writes to destination rows being refreshed. PostgreSQL checks
incoming values against the destination column definitions during COPY.

### Transactions and parallelism

Pgex copies whole tables in parallel, using 8 workers by default. Concurrency is
capped by the source reader limit, also 8 by default. The source planner exports
the snapshot on its own connection. Optional destination table locks use a
separate connection.

Each worker groups tables into a transaction. It keeps adding tables while its
actual copied payload is below 32 MiB, then commits before taking another table.
A whole table can take a transaction beyond that threshold. Change the threshold
with `--target-commit-group-mib`.

A failed transaction rolls back that group's deletes and copies. Earlier committed
groups remain applied; the entire run is not a single destination transaction.
Loss of the source planner session stops the workers and rolls back their
unfinished destination transactions.

### Append and truncate

`--target-skip-delete` appends the selected source rows without removing existing
destination rows. Inserts still obey constraints, so duplicate keys can fail the
transaction. This is an append operation, not an upsert.

For hash partitioning, pgex reads the source leaves you select and loads their
rows through the destination root. Pgex runs DELETE once at that root. With a
DELETE condition, it removes matching rows across the destination tree. Without
a condition, it clears the entire destination tree, even when only some source
leaves are selected. TRUNCATE includes the destination root in the single pre-COPY statement.
COPY then reloads only the selected source leaves.

Try the [hash partition sync example](examples/hash-partition-sync.yml) against
two disposable databases. The test reads that file and prints the source rows
and the destination rows before and after sync.

```sh
cargo test --locked --test integration hash_partition_config_example -- --nocapture
```

`--target-truncate` truncates the selected destination tables in one statement
and commits before COPY workers start. If a foreign key requires a referencing
table outside that truncate set, PostgreSQL rejects the statement and leaves
the destination rows intact, including in replica mode.

**Truncate removes all destination rows, even with a source WHERE condition.**
If COPY later fails, the truncate and any committed COPY groups remain applied.
Use distinct source and destination tables for this mode.

### Triggers, row security, and timeouts

Destination triggers and foreign-key checks run normally. `--target-replica-role`
uses PostgreSQL replica trigger behavior for destination commit groups and the
initial TRUNCATE transaction. It skips ordinary triggers and their foreign-key checks.
It requires permission to set
`session_replication_role`.

`--source-row-security-off` and `--target-row-security-off` ask PostgreSQL to fail
if a statement would be subject to a row-level security policy. They do not grant
permission to bypass a policy. When these flags are false, connection row-security
settings apply normally.

Source disconnect checks run every 1,000 ms during active queries. Set
`--client-connection-check-interval-ms 0` to disable them. Nonzero checks require
server-platform support for connection polling.

All four source transaction timeouts default to 0 (disabled), replacing inherited
role defaults on those sessions. Transaction lifetime limits require PostgreSQL
17+. The source planner session stays idle during transfer, so its idle
limit must accommodate that period. Reader limits apply to transfer reader
transactions. All millisecond settings accept 0–2,147,483,647.

## All options

CLI values below use their YAML equivalent and then the listed default when the
CLI option is absent. Flags with `[=BOOL]` accept a bare flag for `true`.
Use `--target-skip-delete=false`, for example, to explicitly disable a YAML setting.

### Configuration and connections

| CLI option | YAML setting | Default / purpose |
| --- | --- | --- |
| `--config PATH` | — | Optional YAML configuration file. |
| `--source URL` | `source.connection.url` | Required through CLI or YAML; source connection. |
| `--source-user NAME` | `source.connection.user` | URL username, then OS username. |
| `--source-password PASSWORD` | `source.connection.password` | Source password; see credential precedence above. |
| `--ca PATH` | `source.connection.ca_file` | System trust store; optional source CA file. |
| `--target URL` | `target.connection.url` | Required through CLI or YAML; destination connection. |
| `--target-user NAME` | `target.connection.user` | URL username, then OS username. |
| `--target-password PASSWORD` | `target.connection.password` | Destination password; see credential precedence above. |
| `--target-ca PATH` | `target.connection.ca_file` | System trust store; optional destination CA file. |
| `-h`, `--help` | — | Print CLI help and exit. |

### Tables and parameters

| CLI option | YAML setting | Default / purpose |
| --- | --- | --- |
| `--tables TABLE_LIST` | `copy_rules.tables` | Discover source tables; explicit input is one comma-separated list with no spaces around commas. |
| `--where PREDICATE` | `copy_rules.where` | Defaults to all rows when no table-specific filter or column rule applies. Supply a SQL expression without `WHERE`. |
| `--ignore-extension-config-dump-filter[=BOOL]` | `copy_rules.ignore_extension_config_dump_filter` | `false`; ignore pg_dump’s row filter for extension configuration tables. |
| `--param NAME=VALUE` | `params.NAME` | No parameter values; repeat for different names. |

### Source sessions and snapshots

| CLI option | YAML setting | Default / purpose |
| --- | --- | --- |
| `--source-snapshot MODE` | `source.snapshot.mode` | `shared`; accepts `shared` or `per-statement`. |
| `--source-reader-limit N` | `source.snapshot.reader_connection_limit` | `8`; positive maximum number of concurrent source readers. |
| `--source-row-security-off[=BOOL]` | `source.session.row_security_off` | `false`; fail statements subject to row security. |
| `--source-lock-wait-timeout-ms N` | `source.lock_wait_timeout_ms` | `0`; maximum wait for each source lock during discovery. |
| `--client-connection-check-interval-ms N` | `source.snapshot.client_connection_check_interval_ms` | `1000`; disconnect-check interval, 0 disables it. |
| `--source-exporter-transaction-timeout-ms N` | `source.snapshot.exporter_timeouts.transaction_ms` | `0`; source planner transaction lifetime, including discovery. Requires PostgreSQL 17+ when nonzero. |
| `--source-exporter-idle-in-transaction-timeout-ms N` | `source.snapshot.exporter_timeouts.idle_in_transaction_ms` | `0`; source planner session's idle time inside its transaction. |
| `--source-reader-transaction-timeout-ms N` | `source.snapshot.reader_timeouts.transaction_ms` | `0`; each source reader transaction's lifetime. Requires PostgreSQL 17+ when nonzero. |
| `--source-reader-idle-in-transaction-timeout-ms N` | `source.snapshot.reader_timeouts.idle_in_transaction_ms` | `0`; each source reader's idle time inside its transaction. |

### Destination sessions and transfers

| CLI option | YAML setting | Default / purpose |
| --- | --- | --- |
| `--target-parallel-transfers N` | `target.transfer.workers` | `8`; positive worker count, capped by the source reader limit. |
| `--target-commit-group-mib N` | `target.transfer.commit_group_mib` | `32`; positive copied-payload threshold in MiB per worker transaction. |
| `--no-target-locks[=BOOL]` | `target.transfer.no_locks` | `false`; skip job-wide destination table locks. |
| `--target-skip-delete[=BOOL]` | `target.transfer.skip_delete` | `false`; append rows without a preceding DELETE. |
| `--target-truncate[=BOOL]` | `target.transfer.truncate` | `false`; truncate the selected destination tables together before COPY. |
| `--target-replica-role[=BOOL]` | `target.session.replica_role` | `false`; use replica trigger behavior throughout each destination commit group. |
| `--target-row-security-off[=BOOL]` | `target.session.row_security_off` | `false`; fail statements subject to row security. |

### YAML-only filters

| YAML setting | Default / purpose |
| --- | --- |
| `copy_rules.tables[].<schema.table>.where` | Optional source row condition for this table. |
| `copy_rules.tables[].<schema.table>.has_column` | Apply this table's `where` only when the source has this exact column name. |
| `copy_rules.table_rules` | Empty list. Rules are evaluated in YAML order. |
| `copy_rules.table_rules[].has_column` | Required for each rule; exact column name to match. |
| `copy_rules.table_rules[].where` | Required for each rule; condition for matching tables. |
| `copy_rules.table_filters` | Empty map keyed by `schema.table`. |
| `copy_rules.table_filters.<schema.table>.where` | Optional source row condition for a named table during discovery. |
| `copy_rules.table_filters.<schema.table>.has_column` | Optional column check, the same as for an inline table entry. |
| `copy_rules.tables[].<schema.table>.target.delete_where` | Optional destination DELETE condition. |
| `copy_rules.table_filters.<schema.table>.target.delete_where` | The same destination override for a named table during discovery. |

The top-level YAML sections are `source`, `target`, `copy_rules`, and `params`. All fields and
sections are optional except that both connection URLs must be supplied through
CLI or YAML, and rule/filter entries require their fields as listed above.

Existing files using `source.selection` and `target.delete_filters` still work.
To migrate, move the contents of `source.selection` into `copy_rules` and move
each destination condition to `target.delete_where` on the corresponding table.

## Building and contributing

See [CONTRIBUTING.md](CONTRIBUTING.md) for source builds, development setup, testing,
and release packaging.

## License

Pgex is licensed under [MIT](LICENSE). Included dependencies retain their own
licenses; see [third-party license notices](licenses/).
