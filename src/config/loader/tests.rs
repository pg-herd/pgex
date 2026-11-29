use std::path::Path;

use super::yaml::{load, parse};
use crate::{
    config::{
        compiler::compile_config,
        input::{CliInput, PredicateInput, PredicateOrigin},
        snapshot_mode::SnapshotMode,
    },
    predicate::{parameters::validation::ParameterOrigin, parser::parse_predicate},
};

#[tokio::test]
async fn loads_legacy_selection_and_delete_filters_and_preserves_explicit_settings() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pgex.yml");
    tokio::fs::write(
        &path,
        r#"
source:
  connection:
    url: "postgresql://source/app"
    user: sync_user
    ca_file: ca.pem
  session:
    row_security_off: false
  snapshot:
    mode: per-statement
    reader_connection_limit: 3
    exporter_timeouts:
      transaction_ms: 0
    reader_timeouts:
      idle_in_transaction_ms: 250
  selection:
    tables: [public.orders]
    where: >
      account_id = {{id:bigint}}
      AND active
    table_rules:
      - has_column: tenant_id
        where: "tenant_id = {{id:bigint}}"
    table_filters:
      public.orders:
        where: "external_id = {{id:text}}"
target:
  connection:
    url: "postgres://target/app"
  session:
    replica_role: true
  transfer:
    workers: 4
    validate_layouts: false
    no_locks: true
    truncate: true
  delete_filters:
    public.orders: "billing_id = {{id:bigint}}"
params:
  id: "42"
"#,
    )
    .await
    .unwrap();

    let settings = load(&path).await.unwrap().settings;
    assert_eq!(
        settings.source.connection.user.as_deref(),
        Some("sync_user")
    );
    assert_eq!(
        settings.source.connection.ca_file.as_deref(),
        Some(Path::new("ca.pem"))
    );
    assert_eq!(settings.source.session.row_security_off, Some(false));
    assert_eq!(
        settings.source.snapshot.mode,
        Some(SnapshotMode::PerStatement)
    );
    assert_eq!(
        settings
            .source
            .snapshot
            .reader_connection_limit
            .unwrap()
            .get(),
        3
    );
    assert_eq!(
        settings.source.snapshot.exporter_timeouts.transaction_ms,
        Some(0)
    );
    assert_eq!(
        settings
            .source
            .snapshot
            .reader_timeouts
            .idle_in_transaction_ms,
        Some(250)
    );
    assert_eq!(
        settings.source.snapshot.client_connection_check_interval_ms,
        None
    );
    assert_eq!(
        settings.source.selection.tables.unwrap(),
        ["public.orders".parse().unwrap()]
    );

    let shared = settings.source.selection.shared.unwrap();
    assert_eq!(shared.original, "account_id = {{id:bigint}} AND active\n");
    assert_eq!(shared.parsed.sql, "account_id = $1 AND active\n");
    assert!(
        matches!(shared.origin, PredicateOrigin::Yaml { file, field }
        if file == path && field == "source.selection.where")
    );
    assert_eq!(
        settings.source.selection.table_rules.unwrap()[0].has_column,
        "tenant_id"
    );
    assert_eq!(
        settings.source.selection.table_filters.unwrap()[0]
            .condition
            .parsed
            .sql,
        "external_id = $1"
    );
    assert_eq!(settings.target.session.replica_role, Some(true));
    assert_eq!(settings.target.transfer.workers.unwrap().get(), 4);
    assert_eq!(settings.target.transfer.validate_layouts, Some(false));
    assert_eq!(settings.target.transfer.no_locks, Some(true));
    assert_eq!(settings.target.transfer.truncate, Some(true));
    assert_eq!(
        settings.target.delete_filters.unwrap()[0]
            .condition
            .parsed
            .sql,
        "billing_id = $1"
    );
    assert_eq!(settings.params[0].raw_value, "42");
    assert_eq!(
        settings.params[0].origin,
        ParameterOrigin::Yaml { file: path }
    );
}

#[test]
fn gives_the_yaml_field_and_sql_location_for_each_predicate_kind() {
    for (yaml, field) in [
        (
            "source: {selection: {where: 'id = )'}}",
            "source.selection.where",
        ),
        (
            "source: {selection: {table_rules: [{has_column: id, where: 'id = )'}]}}",
            "source.selection.table_rules[0].where",
        ),
        (
            "source: {selection: {tables: [{public.orders: {where: 'id = )'}}]}}",
            "source.selection.tables[0].public.orders.where",
        ),
        (
            "source: {selection: {table_filters: {public.orders: {where: 'id = )'}}}}",
            "source.selection.table_filters.public.orders.where",
        ),
        (
            "target: {delete_filters: {public.orders: 'id = )'}}",
            "target.delete_filters.public.orders",
        ),
        (
            "copy_rules: {tables: [{public.orders: {target: {delete_where: 'id = )'}}}]}",
            "copy_rules.tables[0].public.orders.target.delete_where",
        ),
        (
            "copy_rules: {table_filters: {public.orders: {where: 'id = )'}}}",
            "copy_rules.table_filters.public.orders.where",
        ),
    ] {
        let error = parse_error(yaml);
        assert!(error.contains("pgex.yml"), "{error}");
        assert!(error.contains(field), "{error}");
        assert!(error.contains("Line 1, column 6"), "{error}");
        assert!(error.contains("1 | id = )"), "{error}");
    }
}

#[test]
fn rejects_a_malformed_yaml_predicate_even_with_a_valid_cli_replacement() {
    let mut cli = CliInput::default();
    cli.settings.source.connection.url = Some("postgresql://source/app".into());
    cli.settings.target.connection.url = Some("postgresql://target/app".into());
    cli.settings.source.selection.shared = Some(PredicateInput {
        original: "active".into(),
        parsed: parse_predicate("active").unwrap(),
        origin: PredicateOrigin::Cli {
            flag: "--where".into(),
        },
    });

    let result = parse(
        "source: {selection: {where: 'id = {{broken'}}",
        Path::new("pgex.yml"),
    )
    .and_then(|file| compile_config(cli, Some(file)));
    let error = format!(
        "{:#}",
        result.err().expect("Expected YAML predicate syntax error")
    );
    assert!(error.contains("source.selection.where"), "{error}");
    assert!(error.contains("Expected two closing braces"), "{error}");
}

#[test]
fn defers_missing_and_invalid_parameter_values_to_the_compiler() {
    for (yaml_params, expected) in [
        ("", "Missing parameter 'id'"),
        ("params: {id: 'invalid'}", "must be a valid bigint"),
    ] {
        let yaml =
            format!("source: {{selection: {{where: 'id = {{{{id:bigint}}}}'}}}}\n{yaml_params}");
        let file = parse(&yaml, Path::new("pgex.yml")).unwrap();
        let mut cli = CliInput::default();
        cli.settings.source.connection.url = Some("postgresql://source/app".into());
        cli.settings.target.connection.url = Some("postgresql://target/app".into());
        let error = compile_config(cli, Some(file))
            .err()
            .expect("Expected a parameter error");
        assert!(error.to_string().contains(expected), "{error:#}");
    }
}

#[test]
fn rejects_unknown_fields_duplicate_keys_and_non_string_predicates() {
    for (yaml, expected) in [
        ("target: {transfer: {workerz: 4}}", "workerz"),
        ("params: {id: '1', id: '2'}", "duplicate"),
        (
            "target: {delete_filters: {public.orders: true}}",
            "a YAML string",
        ),
        ("params: {id: 42}", "a YAML string"),
        (
            "copy_rules: {tables: [{public.orders: {target: {delete_where: null}}}]}",
            "a YAML string",
        ),
        (
            "copy_rules: {tables: [{public.orders: {target: {delete_whre: 'active'}}}]}",
            "delete_whre",
        ),
        (
            "copy_rules: {tables: [{public.orders: {has_column: id, target: {delete_where: 'active'}}}]}",
            "has_column requires a where",
        ),
        (
            "source: {selection: {tables: [public.orders]}}\ncopy_rules: {where: 'TRUE'}",
            "copy_rules or legacy source.selection",
        ),
        (
            "source: {selection: {tables: [{public.orders: {wher: 'active'}}]}}",
            "wher",
        ),
        (
            "source: {selection: {tables: [{public.orders: {where: true}}]}}",
            "a YAML string",
        ),
        (
            "source: {selection: {tables: [{public.orders: {where: null}}]}}",
            "a YAML string",
        ),
        (
            "source: {selection: {tables: [{public.orders: {where: 'paid'}, public.products: {}}]}}",
            "exactly one table",
        ),
    ] {
        let error = parse_error(yaml);
        assert!(
            error.to_lowercase().contains(&expected.to_lowercase()),
            "{error}"
        );
    }
}

#[test]
fn rejects_invalid_file_settings_with_their_paths() {
    let error =
        parse_error("source: {connection: {url: 'host=example dbname=app password=private'}}");
    assert!(error.contains("source.connection.url"), "{error}");
    assert!(!error.contains("private"), "{error}");

    let error = parse_error("source: {selection: {tables: [orders]}}");
    assert!(error.contains("source.selection.tables[0]"), "{error}");

    let error = parse_error("source: {snapshot: {reader_timeouts: {transaction_ms: 2147483648}}}");
    assert!(
        error.contains("source.snapshot.reader_timeouts.transaction_ms"),
        "{error}"
    );
}

#[test]
fn selects_all_tables_only_when_the_list_is_omitted() {
    let connections = "source: {connection: {url: 'postgresql://source/db'}}\ntarget: {connection: {url: 'postgresql://target/db'}}";
    for rules in ["", "copy_rules: {}", "copy_rules: {where: 'active'}"] {
        let file = parse(&format!("{connections}\n{rules}"), Path::new("pgex.yml")).unwrap();
        let config = compile_config(CliInput::default(), Some(file)).unwrap();
        assert!(matches!(
            config.source.selection.tables,
            crate::config::compiled::TableSelection::Discover
        ));
    }
    for yaml in [
        "source:\n  selection:",
        "copy_rules:",
        "copy_rules: null",
        "copy_rules:\n  tables:",
    ] {
        assert!(parse(yaml, Path::new("pgex.yml")).is_err(), "{yaml}");
    }
}

#[test]
fn column_guards_require_nonempty_yaml_strings() {
    for guard in ["false", "42", "null", "''", r#""a\0b""#] {
        let rule = format!("{{has_column: {guard}, where: 'tenant_id = 42'}}");
        for rules in [
            format!("tables: [{{public.orders: {rule}}}]"),
            format!("table_filters: {{public.orders: {rule}}}"),
            format!("table_rules: [{rule}]"),
        ] {
            let yaml = format!("copy_rules: {{{rules}}}");
            assert!(parse(&yaml, Path::new("pgex.yml")).is_err(), "{yaml}");
        }
    }
    for guard in ["'false'", "'42'", "'Case Sensitive'"] {
        let yaml = format!(
            "copy_rules: {{tables: [{{public.orders: {{has_column: {guard}, where: 'active'}}}}]}}"
        );
        parse(&yaml, Path::new("pgex.yml")).unwrap();
    }
}

#[test]
fn table_errors_never_print_a_literal_connection_url() {
    let url = "'postgresql://user:private-password@example.com/db'";
    for (rules, expected) in [
        ("copy_rules: {tables: [*url]}", "copy_rules.tables[0]"),
        (
            "copy_rules: {tables: [{*url : {where: 'active'}}]}",
            "copy_rules.tables[0]",
        ),
        (
            "copy_rules: {table_filters: {*url : {where: 'active'}}}",
            "copy_rules.table_filters",
        ),
        (
            "target: {delete_filters: {*url : 'active'}}",
            "target.delete_filters",
        ),
        (
            "copy_rules: {tables: [{*url : {}, *url : {}}]}",
            "duplicate",
        ),
    ] {
        let error = parse_error(&rules.replace("*url", url));
        assert!(error.contains(expected), "{error}");
        assert!(
            !error.contains("postgresql://") && !error.contains("private-password"),
            "error exposed credentials"
        );
    }
}

#[test]
fn rejects_two_source_filters_for_the_same_table() {
    let yaml = "
source:
  connection: {url: 'postgresql://source/app'}
  selection:
    tables:
      - public.orders: {where: 'paid'}
    table_filters:
      public.orders: {where: 'active'}
target:
  connection: {url: 'postgresql://target/app'}
";
    let file = parse(yaml, Path::new("pgex.yml")).unwrap();
    let error = compile_config(CliInput::default(), Some(file))
        .err()
        .expect("conflicting filters should be rejected");
    assert!(error.to_string().contains("Duplicate table"), "{error:#}");
}

#[test]
fn discovery_accepts_a_named_destination_override_without_a_source_filter() {
    let yaml = "
source: {connection: {url: 'postgresql://source/app'}}
target: {connection: {url: 'postgresql://target/app'}}
copy_rules:
  table_filters:
    public.orders:
      target: {delete_where: 'stale'}
";
    let file = parse(yaml, Path::new("pgex.yml")).unwrap();
    let config = compile_config(CliInput::default(), Some(file)).unwrap();
    assert!(matches!(
        config.source.selection.tables,
        crate::config::compiled::TableSelection::Discover
    ));
    assert!(config.source.selection.filters.table_filters.is_empty());
    let [delete] = config.target.delete_filters.as_slice() else {
        panic!("expected one destination delete filter")
    };
    assert_eq!(delete.table, "public.orders".parse().unwrap());
    assert_eq!(delete.condition.sql, "stale");
}

#[test]
fn cli_table_selection_scopes_yaml_filters_and_their_parameters() {
    let yaml = "
source: {connection: {url: 'postgresql://source/app'}}
target: {connection: {url: 'postgresql://target/app'}}
copy_rules:
  tables:
    - public.orders:
        where: 'id = {{orders_only:integer}}'
        target: {delete_where: 'id = {{unsupplied}}'}
    - public.products
  table_filters:
    public.products:
      where: 'tenant_id = {{tenant:integer}}'
      target: {delete_where: 'obsolete'}
params: {tenant: '42', orders_only: '123'}
";
    let compile = |yaml: &str| {
        let file = parse(yaml, Path::new("pgex.yml"))?;
        let mut cli = CliInput::default();
        cli.settings.source.selection.tables = Some(vec!["public.products".parse()?]);
        compile_config(cli, Some(file))
    };
    let config = compile(yaml).unwrap();
    let [source] = config.source.selection.filters.table_filters.as_slice() else {
        panic!("expected only the products source filter");
    };
    let [delete] = config.target.delete_filters.as_slice() else {
        panic!("expected only the products delete filter");
    };
    assert_eq!(source.table, "public.products".parse().unwrap());
    assert_eq!(delete.table, source.table);
    assert_eq!(source.condition.sql, "tenant_id = $1");
    assert_eq!(delete.condition.sql, "obsolete");
    let typo = yaml.replace("orders_only: '123'", "unknown: '123'");
    assert!(
        compile(&typo)
            .err()
            .unwrap()
            .to_string()
            .contains("Unused parameter 'unknown'")
    );
}

#[test]
fn rejects_conflicting_legacy_and_inline_deletes() {
    let yaml = "
source: {connection: {url: 'postgresql://source/app'}}
target:
  connection: {url: 'postgresql://target/app'}
  delete_filters: {public.orders: 'archived'}
copy_rules:
  tables:
    - public.orders: {target: {delete_where: 'stale'}}
";
    let file = parse(yaml, Path::new("pgex.yml")).unwrap();
    let error = compile_config(CliInput::default(), Some(file))
        .err()
        .unwrap();
    assert!(
        error.to_string().contains("destination delete filters"),
        "{error:#}"
    );
}

fn parse_error(yaml: &str) -> String {
    let error = parse(yaml, Path::new("pgex.yml"))
        .err()
        .expect("Expected an invalid file");
    error.to_string()
}

#[test]
fn rejects_secret_aliases_in_public_fields_before_interpreting_the_value() {
    for endpoint in ["source", "target"] {
        for field in ["password", "url"] {
            let value = if field == "url" {
                "postgresql://db.example/private"
            } else {
                "public.orders"
            };
            for destination in [
                "copy_rules: {tables: [*credential]}",
                "copy_rules: {tables: [{*credential : {where: 'TRUE'}}]}",
                "copy_rules: {table_filters: {*credential : {where: 'TRUE'}}}",
                "copy_rules: {where: *credential}",
                "params: {tenant: *credential}",
                "copy_rules: {tables: [{*credential : {}, *credential : {}}]}",
                "copy_rules: {table_rules: [{has_column: tenant_id, where: *credential}]}",
            ] {
                let yaml = format!(
                    "{endpoint}: {{connection: {{{field}: &credential '{value}'}}}}\n{destination}"
                );
                let error = parse_error(&yaml);
                assert!(
                    error.contains(&format!("{endpoint}.connection.{field}")),
                    "{error}"
                );
                assert!(error.contains("line 2, column"), "{error}");
                assert!(!error.contains(value), "error exposed the value");
            }
        }
    }
    let error = parse_error(
        "source: {connection: {password: &pw private}}\ntarget: {connection: {user: *pw}}",
    );
    assert!(
        error.contains("source.connection.password") && !error.contains("private"),
        "{error}"
    );
}

#[test]
fn allows_secret_to_secret_and_public_aliases() {
    let path = Path::new("pgex.yml");
    let file = parse(
        "
source: {connection: {password: &pw private, url: &db 'postgresql://host/app'}}
target: {connection: {password: *pw, url: *db}}
",
        path,
    )
    .unwrap();
    assert_eq!(
        file.settings.target.connection.password.as_deref(),
        Some("private")
    );
    assert_eq!(
        file.settings.target.connection.url.as_deref(),
        Some("postgresql://host/app")
    );

    // Sensitivity belongs to the original field. Equal strings and independently
    // defined public anchors are not credentials, even if used in a password field.
    let file = parse(
        "
params: {public_name: &table public.orders}
source: {connection: {password: *table}}
target: {connection: {password: &other public.orders}}
copy_rules: {tables: [*table]}
",
        path,
    )
    .unwrap();
    assert_eq!(
        file.settings.source.selection.tables.unwrap(),
        ["public.orders".parse().unwrap()]
    );
}

#[test]
fn enforces_alias_boundaries_inside_reused_and_merged_mappings() {
    let source = "source: {connection: &conn {password: 'private', user: 'public'}}";
    for target in [
        "target: {connection: *conn}",
        "target: {connection: {<<: [*conn], user: 'different'}}",
    ] {
        let file = parse(&format!("{source}\n{target}"), Path::new("pgex.yml")).unwrap();
        assert_eq!(
            file.settings.target.connection.password.as_deref(),
            Some("private")
        );
    }
    for public in [
        "params: *conn",
        "params: {<<: *conn}",
        "params: {<<: [*conn]}",
    ] {
        let error = parse_error(&format!("{source}\n{public}"));
        assert!(
            error.contains("source.connection.password") && !error.contains("private"),
            "{error}"
        );
    }
    // A credential defined inside a merge stays protected even if its default is overridden.
    let error = parse_error(
        "source: {connection: {<<: {password: &pw private}, password: replacement}}\nparams: {value: *pw}",
    );
    assert!(
        error.contains("source.connection.password") && !error.contains("private"),
        "{error}"
    );
}
