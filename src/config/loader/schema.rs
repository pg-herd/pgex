use std::{
    collections::BTreeMap,
    fmt,
    num::{NonZeroU32, NonZeroUsize},
    path::PathBuf,
};

use serde::{
    Deserialize, Deserializer,
    de::{Error, IgnoredAny, MapAccess, Visitor},
};

use crate::config::snapshot_mode::SnapshotMode;

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct Document {
    pub source: Source,
    pub target: Target,
    #[serde(default, deserialize_with = "when_present")]
    pub copy_rules: Option<CopyRules>,
    pub params: BTreeMap<String, Text>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct Source {
    pub lock_wait_timeout_ms: Option<u32>,
    pub connection: Connection,
    pub session: SourceSession,
    pub snapshot: Snapshot,
    // Earlier YAML files put copy rules under source.selection.
    #[serde(default, deserialize_with = "when_present")]
    pub selection: Option<CopyRules>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct Connection {
    pub url: Option<String>,
    pub user: Option<String>,
    pub password: Option<String>,
    pub ca_file: Option<PathBuf>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct SourceSession {
    pub row_security_off: Option<bool>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct Snapshot {
    pub mode: Option<SnapshotMode>,
    pub reader_connection_limit: Option<NonZeroUsize>,
    pub client_connection_check_interval_ms: Option<u32>,
    pub exporter_timeouts: Timeouts,
    pub reader_timeouts: Timeouts,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct Timeouts {
    pub transaction_ms: Option<u32>,
    pub idle_in_transaction_ms: Option<u32>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct CopyRules {
    #[serde(default, deserialize_with = "when_present")]
    pub tables: Option<Vec<TableEntry>>,
    #[serde(rename = "where")]
    pub shared: Option<Text>,
    pub ignore_extension_config_dump_filter: Option<bool>,
    pub table_rules: Option<Vec<ColumnRule>>,
    pub table_filters: Option<BTreeMap<String, TableRules>>,
}

pub(super) struct TableEntry {
    pub name: String,
    pub rules: Option<TableRules>,
}

impl<'de> Deserialize<'de> for TableEntry {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct TableEntryVisitor;

        impl<'de> Visitor<'de> for TableEntryVisitor {
            type Value = TableEntry;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a table name or a mapping from one table name to its settings")
            }

            fn visit_str<E: Error>(self, name: &str) -> Result<TableEntry, E> {
                Ok(TableEntry {
                    name: name.to_owned(),
                    rules: None,
                })
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<TableEntry, A::Error> {
                let message = "each entry in tables must name exactly one table";
                let (name, rules) = map.next_entry()?.ok_or_else(|| A::Error::custom(message))?;
                if map.next_key::<IgnoredAny>()?.is_some() {
                    return Err(A::Error::custom(message));
                }
                Ok(TableEntry {
                    name,
                    rules: Some(rules),
                })
            }
        }

        deserializer.deserialize_any(TableEntryVisitor)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ColumnRule {
    pub has_column: ColumnName,
    #[serde(rename = "where")]
    pub condition: Text,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct TableRules {
    #[serde(default, deserialize_with = "when_present")]
    pub has_column: Option<ColumnName>,
    #[serde(rename = "where", default, deserialize_with = "when_present")]
    pub condition: Option<Text>,
    pub target: Option<TableTarget>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct TableTarget {
    pub delete_where: Text,
}

// An omitted field inherits its default. An explicit null must pass the field's type check.
fn when_present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(deserializer).map(Some)
}

pub(super) struct ColumnName(pub String);

impl<'de> Deserialize<'de> for ColumnName {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let Text(name) = Text::deserialize(deserializer)?;
        if name.is_empty() || name.contains('\0') {
            return Err(D::Error::custom(
                "has_column requires a nonempty column name without NUL",
            ));
        }
        Ok(Self(name))
    }
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct Target {
    pub connection: Connection,
    pub session: TargetSession,
    pub transfer: Transfer,
    pub delete_filters: Option<BTreeMap<String, Text>>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct TargetSession {
    pub row_security_off: Option<bool>,
    pub replica_role: Option<bool>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct Transfer {
    pub workers: Option<NonZeroUsize>,
    pub commit_group_mib: Option<NonZeroU32>,
    pub no_locks: Option<bool>,
    pub skip_delete: Option<bool>,
    pub truncate: Option<bool>,
}

/// Require a YAML string for predicates and raw parameter values.
pub(super) struct Text(pub String);

impl<'de> Deserialize<'de> for Text {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct StringVisitor;

        impl Visitor<'_> for StringVisitor {
            type Value = Text;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a YAML string")
            }

            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Text, E> {
                Ok(Text(value.to_owned()))
            }

            fn visit_string<E: serde::de::Error>(self, value: String) -> Result<Text, E> {
                Ok(Text(value))
            }
        }

        deserializer.deserialize_any(StringVisitor)
    }
}
