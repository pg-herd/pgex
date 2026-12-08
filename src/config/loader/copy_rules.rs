use std::{collections::BTreeMap, path::Path};

use anyhow::{Context, Result, anyhow, ensure};

use super::schema;
use crate::{
    config::input::{
        ColumnRuleInput, PredicateInput, PredicateOrigin, SelectionInput, TableFilterInput,
    },
    predicate::{error_format::format_predicate_error, parser::parse_predicate},
    table::QualifiedTable,
};

#[derive(Default)]
pub(super) struct ParsedCopyRules {
    pub selection: SelectionInput,
    pub delete_filters: Option<Vec<TableFilterInput>>,
}

impl ParsedCopyRules {
    pub fn parse(
        rules: schema::CopyRules,
        section: &str,
        legacy_deletes: Option<BTreeMap<String, schema::Text>>,
        path: &Path,
    ) -> Result<Self> {
        let mut parsed = Self::default();
        parsed.selection.ignore_extension_config_dump_filter =
            rules.ignore_extension_config_dump_filter;
        if let Some(entries) = rules.tables {
            let mut tables = Vec::with_capacity(entries.len());
            for (index, entry) in entries.into_iter().enumerate() {
                let field = format!("{section}.tables[{index}]");
                let table = entry.name.parse().with_context(|| field.clone())?;
                if let Some(rules) = entry.rules {
                    let field = format!("{field}.{}", entry.name);
                    parsed.add_table_rules(&table, rules, &field, path)?;
                }
                tables.push(table);
            }
            parsed.selection.tables = Some(tables);
        }
        for (name, rules) in rules.table_filters.unwrap_or_default() {
            let table = name
                .parse()
                .with_context(|| format!("{section}.table_filters"))?;
            let field = format!("{section}.table_filters.{name}");
            parsed.add_table_rules(&table, rules, &field, path)?;
        }
        parsed.selection.shared = rules
            .shared
            .map(|text| predicate(text, path, format!("{section}.where")))
            .transpose()?;
        parsed.selection.table_rules = rules
            .table_rules
            .map(|rules| {
                rules
                    .into_iter()
                    .enumerate()
                    .map(|(index, rule)| {
                        Ok(ColumnRuleInput {
                            has_column: rule.has_column.0,
                            condition: predicate(
                                rule.condition,
                                path,
                                format!("{section}.table_rules[{index}].where"),
                            )?,
                        })
                    })
                    .collect::<Result<_>>()
            })
            .transpose()?;
        for (name, condition) in legacy_deletes.unwrap_or_default() {
            let table = name.parse().context("target.delete_filters")?;
            let field = format!("target.delete_filters.{name}");
            parsed.add_delete_filter(table, predicate(condition, path, field)?);
        }
        Ok(parsed)
    }

    fn add_table_rules(
        &mut self,
        table: &QualifiedTable,
        rules: schema::TableRules,
        field: &str,
        path: &Path,
    ) -> Result<()> {
        ensure!(
            rules.has_column.is_none() || rules.condition.is_some(),
            "{field}.has_column requires a where condition"
        );
        ensure!(
            rules.condition.is_some() || rules.target.is_some(),
            "{field} needs a where or target.delete_where condition"
        );
        if let Some(condition) = rules.condition {
            self.selection
                .table_filters
                .get_or_insert_with(Vec::new)
                .push(TableFilterInput {
                    table: table.clone(),
                    has_column: rules.has_column.map(|name| name.0),
                    condition: predicate(condition, path, format!("{field}.where"))?,
                });
        }
        if let Some(target) = rules.target {
            let condition = predicate(
                target.delete_where,
                path,
                format!("{field}.target.delete_where"),
            )?;
            self.add_delete_filter(table.clone(), condition);
        }
        Ok(())
    }

    fn add_delete_filter(&mut self, table: QualifiedTable, condition: PredicateInput) {
        self.delete_filters
            .get_or_insert_with(Vec::new)
            .push(TableFilterInput {
                table,
                has_column: None,
                condition,
            });
    }
}

fn predicate(text: schema::Text, path: &Path, field: String) -> Result<PredicateInput> {
    let original = text.0;
    let parsed = parse_predicate(&original)
        .map_err(|error| anyhow!("{field}\n{}", format_predicate_error(&original, &error)))?;
    Ok(PredicateInput {
        original,
        parsed,
        origin: PredicateOrigin::Yaml {
            file: path.to_owned(),
            field,
        },
    })
}
