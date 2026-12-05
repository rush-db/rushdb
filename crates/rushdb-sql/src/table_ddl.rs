//! `ALTER TABLE` on a record table (a label).
//!
//! Records are schemaless, so a column exists while some record of the
//! label has the property. What `ALTER TABLE` can change is therefore what
//! the label's records hold and what the label requires:
//!
//! - `RENAME COLUMN a TO b` moves every value of `a` to `b` on the label's
//!   records, with the label's indexes on `a` (one commit; other labels keep
//!   `a`).
//! - `DROP COLUMN [IF EXISTS] a` removes `a` from the label's records.
//! - `ADD COLUMN [IF NOT EXISTS] x <type> NOT NULL [DEFAULT v]` requires `x`
//!   on the label: existing records without it get the default in the same
//!   commit, and later writes without it get the default (or are refused
//!   when there is none). A nullable `ADD COLUMN` declares nothing a
//!   schemaless label could keep, so it is refused.
//! - `ALTER COLUMN x SET NOT NULL` / `DROP NOT NULL` / `SET DEFAULT v` /
//!   `DROP DEFAULT` declare, drop or change that requirement.
//!
//! A default is evaluated once, when it is declared (`now()` is the time of
//! the `ALTER TABLE`), and cast to the column's type when one is given.

use std::sync::Arc;

use datafusion::sql::parser::{DFParser, Statement as DFStatement};
use datafusion::sql::sqlparser::ast::{
    AlterColumnOperation, AlterTableOperation, ColumnDef, ColumnOption, Statement,
};
use datafusion::sql::sqlparser::dialect::PostgreSqlDialect;
use rushdb_lmpg::{Lmpg, LmpgError};
use serde_json::Value as Json;

use crate::{SqlError, SqlMutationResult};

/// One `ALTER TABLE` change. Table and column names are as SQL resolves
/// them: quoted keeps its case, unquoted is lowercased.
#[derive(Debug, Clone, PartialEq)]
pub enum TableDdl {
    /// `RENAME COLUMN from TO to`.
    RenameColumn {
        /// Table name.
        table: String,
        /// Current column name.
        from: String,
        /// New column name.
        to: String,
    },
    /// `DROP COLUMN [IF EXISTS] column`.
    DropColumn {
        /// Table name.
        table: String,
        /// Column name.
        column: String,
        /// `IF EXISTS`: no error when no record has the column.
        if_exists: bool,
    },
    /// `ADD COLUMN [IF NOT EXISTS] column <type> NOT NULL [DEFAULT v]`, or
    /// `ALTER COLUMN column SET NOT NULL` (no default, no type).
    Require {
        /// Table name.
        table: String,
        /// Column name.
        column: String,
        /// The default expression's SQL text.
        default: Option<String>,
        /// The column's declared type, which the default is cast to.
        data_type: Option<String>,
        /// `ADD COLUMN IF NOT EXISTS`: no change when a record has it.
        if_not_exists: bool,
    },
    /// `ALTER COLUMN column DROP NOT NULL`.
    DropNotNull {
        /// Table name.
        table: String,
        /// Column name.
        column: String,
    },
    /// `ALTER COLUMN column SET DEFAULT v` / `DROP DEFAULT` on a required
    /// column.
    SetDefault {
        /// Table name.
        table: String,
        /// Column name.
        column: String,
        /// The default expression's SQL text; `None` drops it.
        default: Option<String>,
    },
}

fn unsupported(message: impl Into<String>) -> SqlError {
    SqlError::UnsupportedMutation(message.into())
}

fn column_def(table: &str, def: &ColumnDef, if_not_exists: bool) -> Result<TableDdl, SqlError> {
    let mut not_null = false;
    let mut default = None;
    for option in &def.options {
        match &option.option {
            ColumnOption::NotNull => not_null = true,
            ColumnOption::Null => not_null = false,
            ColumnOption::Default(expr) => default = Some(expr.to_string()),
            other => {
                return Err(unsupported(format!(
                    "ADD COLUMN option `{other}` is unsupported"
                )))
            }
        }
    }
    if !not_null {
        return Err(unsupported(
            "ADD COLUMN declares only a NOT NULL column (records are schemaless: \
             write values to add a nullable property)",
        ));
    }
    Ok(TableDdl::Require {
        table: table.to_owned(),
        column: crate::dml::column_name(&def.name),
        default,
        data_type: Some(def.data_type.to_string()),
        if_not_exists,
    })
}

/// The change `sql` makes, when it is an `ALTER TABLE`; `None` for any
/// other statement.
///
/// # Errors
/// [`SqlError::Parse`] for SQL that does not parse;
/// [`SqlError::UnsupportedMutation`] for an `ALTER TABLE` this engine does
/// not run (several operations, another operation kind, a qualified name).
pub fn parse_table_ddl(sql: &str) -> Result<Option<TableDdl>, SqlError> {
    if !sql
        .trim_start()
        .get(..5)
        .is_some_and(|word| word.eq_ignore_ascii_case("alter"))
    {
        return Ok(None);
    }
    let statements = DFParser::parse_sql_with_dialect(sql, &PostgreSqlDialect {})
        .map_err(|error| SqlError::Parse(error.to_string()))?;
    if statements.len() != 1 {
        return Ok(None);
    }
    let Some(DFStatement::Statement(statement)) = statements.front() else {
        return Ok(None);
    };
    let Statement::AlterTable(alter) = statement.as_ref() else {
        return Ok(None);
    };
    let table = crate::unqualified_table_name(&alter.name)?;
    let [operation] = alter.operations.as_slice() else {
        return Err(unsupported("ALTER TABLE takes one operation per statement"));
    };
    let ddl = match operation {
        AlterTableOperation::RenameColumn {
            old_column_name,
            new_column_name,
        } => TableDdl::RenameColumn {
            table,
            from: crate::dml::column_name(old_column_name),
            to: crate::dml::column_name(new_column_name),
        },
        AlterTableOperation::DropColumn {
            column_names,
            if_exists,
            ..
        } => {
            let [column] = column_names.as_slice() else {
                return Err(unsupported("DROP COLUMN takes one column per statement"));
            };
            TableDdl::DropColumn {
                table,
                column: crate::dml::column_name(column),
                if_exists: *if_exists,
            }
        }
        AlterTableOperation::AddColumn {
            if_not_exists,
            column_def: def,
            ..
        } => column_def(&table, def, *if_not_exists)?,
        AlterTableOperation::AlterColumn { column_name, op } => {
            let column = crate::dml::column_name(column_name);
            match op {
                AlterColumnOperation::SetNotNull => TableDdl::Require {
                    table,
                    column,
                    default: None,
                    data_type: None,
                    if_not_exists: false,
                },
                AlterColumnOperation::DropNotNull => TableDdl::DropNotNull { table, column },
                AlterColumnOperation::SetDefault { value } => TableDdl::SetDefault {
                    table,
                    column,
                    default: Some(value.to_string()),
                },
                AlterColumnOperation::DropDefault => TableDdl::SetDefault {
                    table,
                    column,
                    default: None,
                },
                other => {
                    return Err(unsupported(format!(
                        "ALTER COLUMN {other} is unsupported (records are schemaless; \
                         change values with UPDATE)"
                    )))
                }
            }
        }
        other => {
            return Err(unsupported(format!(
                "ALTER TABLE {other} is unsupported; RENAME COLUMN, DROP COLUMN, \
                 ADD COLUMN ... NOT NULL and ALTER COLUMN [SET|DROP] NOT NULL / DEFAULT run"
            )))
        }
    };
    Ok(Some(ddl))
}

fn engine_error(error: LmpgError) -> SqlError {
    match error {
        LmpgError::NotFound(message) => SqlError::Undefined(message),
        LmpgError::WriteConflict(reason) => SqlError::WriteConflict(reason),
        other => SqlError::Commit(other.to_reason()),
    }
}

/// The value of default expression `default`, cast to `data_type` when
/// given, as the write path stores it.
async fn evaluate_default(
    lmpg: &Lmpg,
    default: &str,
    data_type: Option<&str>,
) -> Result<Json, SqlError> {
    let expr = match data_type {
        Some(data_type) => format!("CAST(({default}) AS {data_type})"),
        None => format!("({default})"),
    };
    let snapshot = Arc::new(lmpg.store.read_view()?);
    let context = crate::context_in_view(lmpg, &snapshot, None)?;
    let dataframe = context
        .context
        .sql(&format!("SELECT {expr} AS \"v\""))
        .await
        .map_err(crate::planning_error)?;
    let data_type = dataframe.schema().field(0).data_type().clone();
    let batches = dataframe
        .collect()
        .await
        .map_err(|error| context.stream_error(&error))?;
    let mut rows = Vec::new();
    let mut decoded = 0usize;
    for batch in &batches {
        crate::append_batch_rows_with_budget(batch, &mut rows, &mut decoded, None)?;
    }
    let value = rows
        .first()
        .and_then(|row| row.get("v"))
        .cloned()
        .unwrap_or(Json::Null);
    if value.is_null() {
        return Err(unsupported("a NOT NULL column's default cannot be NULL"));
    }
    Ok(crate::typed_sql_value(&value, &data_type).unwrap_or(value))
}

fn done(affected: u64, commit_index: u64) -> SqlMutationResult {
    let mut count = crate::Row::new();
    count.insert("count".into(), Json::from(affected));
    SqlMutationResult {
        rows: vec![count],
        affected,
        commit_index,
    }
}

/// Run one `ALTER TABLE` change on the label its table names. The answer's
/// count is the records whose values the change wrote.
///
/// # Errors
/// [`SqlError::Undefined`] for a table no record has (or a column to rename
/// that no record of it has); [`SqlError::Commit`] when a record refuses a
/// requirement or a name is taken; storage and commit errors.
pub fn execute_table_ddl(lmpg: &Lmpg, ddl: &TableDdl) -> Result<SqlMutationResult, SqlError> {
    crate::block_on(execute_table_ddl_async(lmpg, ddl))
}

/// Async form of [`execute_table_ddl`].
///
/// # Errors
/// Returns the same errors as [`execute_table_ddl`].
pub async fn execute_table_ddl_async(
    lmpg: &Lmpg,
    ddl: &TableDdl,
) -> Result<SqlMutationResult, SqlError> {
    let label_of = |table: &str| -> Result<String, SqlError> {
        let snapshot = lmpg.store.read_view()?;
        crate::dml::target_label(lmpg, &snapshot, table)
            .map_err(|_| SqlError::Undefined(format!("table `{table}` does not exist")))
    };
    match ddl {
        TableDdl::RenameColumn { table, from, to } => {
            let change = lmpg
                .rename_property(&label_of(table)?, from, to)
                .map_err(engine_error)?;
            Ok(done(change.records, change.commit_index))
        }
        TableDdl::DropColumn {
            table,
            column,
            if_exists,
        } => {
            let change = lmpg
                .delete_label_property(&label_of(table)?, column)
                .map_err(engine_error)?;
            if change.records == 0 && !if_exists {
                return Err(SqlError::Undefined(format!(
                    "column `{column}` of table `{table}` does not exist"
                )));
            }
            Ok(done(change.records, change.commit_index))
        }
        TableDdl::Require {
            table,
            column,
            default,
            data_type,
            if_not_exists,
        } => {
            let label = label_of(table)?;
            if *if_not_exists {
                let snapshot = lmpg.store.read_view()?;
                if !rushdb_lmpg::index::record_property_types(&snapshot, lmpg.tenant, column)?
                    .is_empty()
                {
                    return Ok(done(0, snapshot.commit_index()));
                }
            }
            let default = match default {
                Some(default) => Some(evaluate_default(lmpg, default, data_type.as_deref()).await?),
                None => None,
            };
            let declared = lmpg
                .declare_required(&label, column, default.as_ref())
                .map_err(engine_error)?;
            Ok(done(declared.filled, declared.commit_index))
        }
        TableDdl::DropNotNull { table, column } => {
            lmpg.drop_required(&label_of(table)?, column)
                .map_err(engine_error)?;
            Ok(done(0, lmpg.store.committed_version()))
        }
        TableDdl::SetDefault {
            table,
            column,
            default,
        } => {
            let label = label_of(table)?;
            let snapshot = lmpg.store.read_view()?;
            let normalized = rushdb_types::value::normalize_name(column);
            if !rushdb_lmpg::required::rules(&snapshot, lmpg.tenant, Some(&label))?
                .iter()
                .any(|rule| rule.property == normalized)
            {
                return Err(unsupported(format!(
                    "column `{column}` of `{table}` is not NOT NULL: a default applies to \
                     a required column (ADD COLUMN ... NOT NULL DEFAULT, or SET NOT NULL first)"
                )));
            }
            let default = match default {
                Some(default) => Some(evaluate_default(lmpg, default, None).await?),
                None => None,
            };
            let declared = lmpg
                .declare_required(&label, column, default.as_ref())
                .map_err(engine_error)?;
            Ok(done(declared.filled, declared.commit_index))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alter_table_parses_into_label_changes() {
        assert_eq!(
            parse_table_ddl(r#"ALTER TABLE "Member" RENAME COLUMN "Old" TO new_name"#).unwrap(),
            Some(TableDdl::RenameColumn {
                table: "member".into(),
                from: "Old".into(),
                to: "new_name".into(),
            })
        );
        assert_eq!(
            parse_table_ddl("ALTER TABLE t ADD COLUMN tier TEXT NOT NULL DEFAULT 'basic'").unwrap(),
            Some(TableDdl::Require {
                table: "t".into(),
                column: "tier".into(),
                default: Some("'basic'".into()),
                data_type: Some("TEXT".into()),
                if_not_exists: false,
            })
        );
        assert_eq!(
            parse_table_ddl("alter table t alter column tier drop default").unwrap(),
            Some(TableDdl::SetDefault {
                table: "t".into(),
                column: "tier".into(),
                default: None,
            })
        );
        assert!(parse_table_ddl("SELECT 1").unwrap().is_none());
        assert!(parse_table_ddl("UPDATE t SET a = 1").unwrap().is_none());
        for refused in [
            "ALTER TABLE t ADD COLUMN x TEXT",
            "ALTER TABLE t RENAME TO u",
            "ALTER TABLE t ALTER COLUMN x TYPE TEXT",
            "ALTER TABLE t DROP COLUMN a, DROP COLUMN b",
        ] {
            assert!(
                matches!(
                    parse_table_ddl(refused),
                    Err(SqlError::UnsupportedMutation(_))
                ),
                "{refused}"
            );
        }
    }
}
