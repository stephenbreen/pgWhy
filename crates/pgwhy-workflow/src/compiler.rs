//! Deterministic SQL compiler for Workflows v2 visual step blocks and `{{param}}` substitution.
//!
//! Every visual step compiles cleanly to inspectable PostgreSQL SQL using
//! [`pgwhy_core::introspect::quote_ident_always`] and strict literal quoting/validation, so:
//! - users can toggle **Preview SQL** on any visual step card;
//! - users can click **Convert to SQL** on any visual block while preserving `{{param}}` bindings;
//! - the engine executes the exact same compiled SQL (with secrets bound in memory only).

use crate::pipeline::*;
use crate::real::ScriptSource;
use pgwhy_core::introspect::quote_ident_always;
use pgwhy_core::secret::Secret;
use pgwhy_core::{AppError, AppResult, ErrorKind};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap};

/// How `{{param}}` references are rendered during compilation.
pub enum CompileMode<'a> {
    /// Preserve `{{param_name}}` placeholders verbatim (used by "Convert to SQL").
    Template,
    /// Substitute non-secret values/defaults and mask secrets as `'••••••••'` (used by "Preview SQL"
    /// and safe history snapshots — never reveals secret values).
    Preview { values: &'a HashMap<String, String> },
    /// Substitute actual bound values for execution (kept in memory only; never logged or persisted).
    Execute {
        values: &'a HashMap<String, String>,
        secrets: &'a HashMap<String, Secret>,
    },
}

/// The compiled SQL and static analysis metadata for one workflow step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompiledStep {
    pub step_id: String,
    pub step_name: String,
    pub sql: String,
    pub no_transaction: bool,
    pub is_verify: bool,
    /// Non-fatal static warnings (e.g., `DELETE` without `WHERE`, `{{param}}` inside quotes).
    #[serde(default)]
    pub warnings: Vec<String>,
    /// Fatal static problems (e.g., psql meta-commands, explicit `BEGIN`/`COMMIT`, `VACUUM` in TX).
    #[serde(default)]
    pub problems: Vec<String>,
    /// Declared parameter names referenced by this step.
    #[serde(default)]
    pub referenced_params: Vec<String>,
}

/// Qualified `"schema"."table"` identifier, refusing empty names.
fn qualified_table(schema: &str, table: &str) -> AppResult<String> {
    let s = schema.trim();
    let t = table.trim();
    if t.is_empty() {
        return Err(AppError::new(
            ErrorKind::Config,
            "a step is missing its table name",
        ));
    }
    // An empty schema must not fall back to `search_path`; the builder UI assumes `public`.
    let s = if s.is_empty() { "public" } else { s };
    Ok(format!(
        "{}.{}",
        quote_ident_always(s),
        quote_ident_always(t)
    ))
}

/// Reject expression fragments that could escape their position: a line/block comment or a
/// semicolon outside quotes would comment out or terminate the surrounding statement.
fn check_expression_safe(sql: &str) -> AppResult<()> {
    let bytes = sql.as_bytes();
    let len = bytes.len();
    let bad = |what: &str| {
        Err(AppError::new(
            ErrorKind::Config,
            format!("SQL expression cannot contain {what} outside quotes: {sql}"),
        )
        .with_hint("use a single expression; put multiple statements in a Run SQL step"))
    };
    let mut i = 0;
    while i < len {
        match bytes[i] {
            b'-' if i + 1 < len && bytes[i + 1] == b'-' => return bad("a line comment (--)"),
            b'/' if i + 1 < len && bytes[i + 1] == b'*' => return bad("a block comment (/* */)"),
            b';' => return bad("a semicolon"),
            q @ (b'\'' | b'"') => {
                let escape = q == b'\''
                    && i > 0
                    && matches!(bytes[i - 1], b'e' | b'E')
                    && (i == 1 || !is_ident_byte(bytes[i - 2]));
                i += 1;
                while i < len {
                    if escape && bytes[i] == b'\\' && i + 1 < len {
                        i += 2;
                    } else if bytes[i] == q {
                        if i + 1 < len && bytes[i + 1] == q {
                            i += 2;
                        } else {
                            break;
                        }
                    } else {
                        i += 1;
                    }
                }
            }
            b'$' if i == 0 || !is_ident_byte(bytes[i - 1]) => {
                if let Some(tag_end) = dollar_tag_end(bytes, i) {
                    let tag = &sql[i..=tag_end];
                    match sql[tag_end + 1..].find(tag) {
                        Some(rel) => i = tag_end + 1 + rel + tag.len() - 1,
                        None => return Ok(()),
                    }
                }
            }
            _ => {}
        }
        i += 1;
    }
    Ok(())
}

/// Quote a PostgreSQL string literal that is safe under both `standard_conforming_strings`
/// settings: plain `'..'` when the value has no backslash, otherwise an `E'..'` literal with both
/// backslash and quote escaped. Rejects NUL bytes.
pub fn quote_sql_literal(value: &str) -> AppResult<String> {
    if value.contains('\0') {
        return Err(AppError::new(
            ErrorKind::Config,
            "SQL text values cannot contain NUL (\\0) bytes",
        ));
    }
    if value.contains('\\') {
        let escaped = value.replace('\\', "\\\\").replace('\'', "''");
        return Ok(format!("E'{escaped}'"));
    }
    Ok(format!("'{}'", value.replace('\'', "''")))
}

struct CompilerCtx<'a> {
    params: HashMap<&'a str, &'a WorkflowParam>,
    mode: &'a CompileMode<'a>,
    referenced: BTreeSet<String>,
    warnings: Vec<String>,
    /// Blocking problems found while compiling (merged into [`CompiledStep::problems`]).
    problems: Vec<String>,
    /// Name of the step being compiled (for error messages).
    step_name: String,
    /// True only while compiling an insert cell, where `NULL` is a legitimate value.
    allow_null: bool,
}

impl<'a> CompilerCtx<'a> {
    fn new(params: &'a [WorkflowParam], mode: &'a CompileMode<'a>) -> Self {
        Self {
            params: params.iter().map(|p| (p.name.as_str(), p)).collect(),
            mode,
            referenced: BTreeSet::new(),
            warnings: Vec::new(),
            problems: Vec::new(),
            step_name: String::new(),
            allow_null: false,
        }
    }

    /// An empty filter on a DELETE/UPDATE is only allowed with explicit `all_rows` intent;
    /// otherwise it is a blocking problem (a typo'd or missing `conditions` key must not silently
    /// become "every row"). With intent it stays as a visible warning.
    fn check_unscoped(&mut self, qt: &str, verb: &str, all_rows: bool) {
        if all_rows {
            self.warnings
                .push(format!("{verb} every row in {qt} (no WHERE filter)."));
        } else {
            self.problems.push(format!(
                "{verb} every row in {qt} because it has no WHERE conditions; add a filter, or confirm \"all rows\" on this step"
            ));
        }
    }

    /// Execute-mode handling of an unset optional parameter.
    ///
    /// Rule: `NULL` is only a sensible substitute where it is a legitimate value (an insert cell).
    /// Everywhere else it changes meaning destructively: a hash salt or `FixedValue` would write
    /// `NULL` into every matched row, `col = NULL` silently matches nothing, `IN (NULL)` never
    /// matches, and an expression may concatenate to `NULL`. There an unset optional parameter is a
    /// blocking error that names the parameter and the step.
    fn unset_optional(&self, name: &str) -> AppResult<String> {
        if self.allow_null {
            return Ok("NULL".into());
        }
        Err(AppError::new(
            ErrorKind::Refused,
            format!(
                "optional parameter \"{name}\" has no value but step \"{}\" uses it where NULL would change the result (mask salt, hash input, comparison or expression)",
                self.step_name
            ),
        )
        .with_hint(format!(
            "give \"{name}\" a value or default, or mark it required"
        )))
    }

    /// Record a blocking problem for every declared `{{param}}` placeholder found inside a quoted
    /// region (`kind` describes the region). Placeholders are never substituted there, so letting
    /// the SQL run would execute the literal placeholder text (e.g. a delete that matches nothing,
    /// or everything).
    fn flag_quoted_placeholders(&mut self, region: &str, kind: &str) {
        let mut names: Vec<String> = Vec::new();
        let mut rest = region;
        while let Some(start) = rest.find("{{") {
            let after = &rest[start + 2..];
            let Some(end) = after.find("}}") else { break };
            let candidate = after[..end].trim();
            if self.params.contains_key(candidate) && !names.iter().any(|n| n == candidate) {
                names.push(candidate.to_string());
            }
            rest = &after[end + 2..];
        }
        for name in names {
            let needle = format!("{{{{{name}}}}}");
            let msg = if kind == "a dollar-quoted body" {
                format!(
                    "parameter {needle} appears inside a dollar-quoted body (e.g. a DO block or function body) and is never substituted there; restructure so the value is passed outside the body"
                )
            } else {
                format!(
                    "parameter {needle} appears inside {kind} and would not be substituted; write {needle} unquoted so pgWhy quotes it safely"
                )
            };
            if !self.problems.contains(&msg) {
                self.problems.push(msg);
            }
        }
    }

    fn resolve_param_sql(&mut self, name: &str) -> AppResult<String> {
        let Some(decl) = self.params.get(name).copied() else {
            return Err(AppError::new(
                ErrorKind::Config,
                format!("unknown workflow parameter \"{{{{{name}}}}}\""),
            )
            .with_hint(format!(
                "declare parameter \"{name}\" in the workflow's Parameters section"
            )));
        };
        self.referenced.insert(name.to_string());
        match self.mode {
            CompileMode::Template => Ok(format!("{{{{{name}}}}}")),
            CompileMode::Preview { values } => {
                if decl.kind == ParamType::Secret {
                    return Ok("'••••••••'".into());
                }
                let val = values
                    .get(name)
                    .map(String::as_str)
                    .filter(|s| !s.is_empty())
                    .or_else(|| decl.default.as_deref().filter(|s| !s.is_empty()));
                match val {
                    Some(v) => format_typed_param(decl, v),
                    None => match decl.kind {
                        ParamType::Number => Ok(format!("0 /* {{{{{name}}}}} */")),
                        ParamType::Text | ParamType::FilePath | ParamType::Secret => {
                            Ok(format!("'{{{{{name}}}}}'"))
                        }
                    },
                }
            }
            CompileMode::Execute { values, secrets } => {
                if decl.kind == ParamType::Secret {
                    match secrets.get(name) {
                        Some(s) if !s.expose().is_empty() => quote_sql_literal(s.expose()),
                        _ if !decl.required => self.unset_optional(name),
                        _ => Err(AppError::new(
                            ErrorKind::Refused,
                            format!("missing required secret parameter \"{name}\""),
                        )),
                    }
                } else {
                    let val = values
                        .get(name)
                        .map(String::as_str)
                        .filter(|s| !s.is_empty())
                        .or_else(|| decl.default.as_deref().filter(|s| !s.is_empty()));
                    match val {
                        Some(v) => format_typed_param(decl, v),
                        None if !decl.required => self.unset_optional(name),
                        None => Err(AppError::new(
                            ErrorKind::Refused,
                            format!("missing required parameter \"{name}\""),
                        )),
                    }
                }
            }
        }
    }

    /// Substitute `{{param}}` references inside a raw SQL fragment or expression, respecting SQL
    /// quotes and comments so string literals and comments are never corrupted.
    fn substitute_sql(&mut self, sql: &str) -> AppResult<String> {
        let bytes = sql.as_bytes();
        let len = bytes.len();
        let mut out = String::with_capacity(len);
        let mut i = 0;

        while i < len {
            // Line comment `-- ... \n`
            if bytes[i] == b'-' && i + 1 < len && bytes[i + 1] == b'-' {
                let start = i;
                i += 2;
                while i < len && bytes[i] != b'\n' {
                    i += 1;
                }
                out.push_str(&sql[start..i]);
                continue;
            }
            // Nested block comment `/* ... */`
            if bytes[i] == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
                let start = i;
                i += 2;
                let mut depth = 1usize;
                while i < len && depth > 0 {
                    if bytes[i] == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
                        depth += 1;
                        i += 2;
                    } else if bytes[i] == b'*' && i + 1 < len && bytes[i + 1] == b'/' {
                        depth -= 1;
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
                out.push_str(&sql[start..i]);
                continue;
            }
            // Single-quoted string `'...'` (with `''` escapes; `E'...'` also honours backslashes)
            if bytes[i] == b'\'' {
                let start = i;
                // `E'..'` / `e'..'` only when the `E` itself starts a token.
                let escape_string = start > 0
                    && matches!(bytes[start - 1], b'e' | b'E')
                    && (start == 1 || !is_ident_byte(bytes[start - 2]));
                i += 1;
                while i < len {
                    if escape_string && bytes[i] == b'\\' && i + 1 < len {
                        i += 2;
                    } else if bytes[i] == b'\'' {
                        if i + 1 < len && bytes[i + 1] == b'\'' {
                            i += 2;
                        } else {
                            i += 1;
                            break;
                        }
                    } else {
                        i += 1;
                    }
                }
                let literal = &sql[start..i];
                let kind = if escape_string {
                    "an E'' string"
                } else {
                    "a single-quoted string"
                };
                self.flag_quoted_placeholders(literal, kind);
                out.push_str(literal);
                continue;
            }
            // Double-quoted identifier `"..."`
            if bytes[i] == b'"' {
                let start = i;
                i += 1;
                while i < len {
                    if bytes[i] == b'"' {
                        if i + 1 < len && bytes[i + 1] == b'"' {
                            i += 2;
                        } else {
                            i += 1;
                            break;
                        }
                    } else {
                        i += 1;
                    }
                }
                out.push_str(&sql[start..i]);
                continue;
            }
            // Dollar-quoted body `$tag$...$tag$`
            // (a `$` continuing an identifier like `a$b$` is not a tag opener)
            if bytes[i] == b'$' && (i == 0 || !is_ident_byte(bytes[i - 1])) {
                if let Some(tag_end) = dollar_tag_end(bytes, i) {
                    let tag = &sql[i..=tag_end];
                    let body_start = tag_end + 1;
                    if let Some(rel) = sql[body_start..].find(tag) {
                        let end = body_start + rel + tag.len();
                        self.flag_quoted_placeholders(
                            &sql[body_start..end],
                            "a dollar-quoted body",
                        );
                        out.push_str(&sql[i..end]);
                        i = end;
                        continue;
                    } else {
                        self.flag_quoted_placeholders(&sql[body_start..], "a dollar-quoted body");
                        out.push_str(&sql[i..]);
                        break;
                    }
                }
            }
            // Parameter placeholder `{{name}}`
            if bytes[i] == b'{' && i + 1 < len && bytes[i + 1] == b'{' {
                if let Some(rel_end) = sql[i + 2..].find("}}") {
                    let candidate = sql[i + 2..i + 2 + rel_end].trim();
                    if is_valid_param_name(candidate) {
                        let replacement = self.resolve_param_sql(candidate)?;
                        out.push_str(&replacement);
                        i = i + 2 + rel_end + 2;
                        continue;
                    }
                }
            }
            let ch = sql[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
        Ok(out)
    }

    fn compile_cell(&mut self, cell: &CellValue) -> AppResult<String> {
        match cell {
            CellValue::Literal { value } => quote_sql_literal(value),
            CellValue::Number { value } => {
                let trimmed = value.trim();
                if !is_valid_number_literal(trimmed) {
                    return Err(AppError::new(
                        ErrorKind::Config,
                        format!("\"{value}\" is not a valid numeric literal"),
                    ));
                }
                Ok(trimmed.to_string())
            }
            CellValue::Bool { value } => Ok(if *value { "TRUE" } else { "FALSE" }.into()),
            CellValue::Null => Ok("NULL".into()),
            CellValue::Default => Ok("DEFAULT".into()),
            CellValue::Param { name } => self.resolve_param_sql(name),
            CellValue::Expr { sql } => {
                let trimmed = sql.trim();
                if trimmed.is_empty() {
                    return Err(AppError::new(
                        ErrorKind::Config,
                        "SQL expression cell cannot be empty",
                    ));
                }
                check_expression_safe(trimmed)?;
                Ok(format!("({})", self.substitute_sql(trimmed)?))
            }
            CellValue::List { items } => {
                if items.is_empty() {
                    return Err(AppError::new(
                        ErrorKind::Config,
                        "IN (...) list must contain at least one value",
                    ));
                }
                let mut compiled = Vec::with_capacity(items.len());
                for item in items {
                    compiled.push(self.compile_cell(item)?);
                }
                Ok(format!("({})", compiled.join(", ")))
            }
        }
    }

    fn compile_where(
        &mut self,
        conditions: &[Predicate],
        combinator: LogicalOp,
    ) -> AppResult<Option<String>> {
        if conditions.is_empty() {
            return Ok(None);
        }
        let joiner = match combinator {
            LogicalOp::And => " AND ",
            LogicalOp::Or => " OR ",
        };
        let mut parts = Vec::with_capacity(conditions.len());
        for cond in conditions {
            let col = cond.column.trim();
            if col.is_empty() {
                return Err(AppError::new(
                    ErrorKind::Config,
                    "a WHERE condition is missing its column name",
                ));
            }
            let qcol = quote_ident_always(col);
            let expr = match cond.op {
                FilterOp::IsNull => format!("{qcol} IS NULL"),
                FilterOp::IsNotNull => format!("{qcol} IS NOT NULL"),
                FilterOp::In | FilterOp::NotIn => {
                    let kw = if cond.op == FilterOp::In {
                        "IN"
                    } else {
                        "NOT IN"
                    };
                    let val = cond.value.as_ref().ok_or_else(|| {
                        AppError::new(
                            ErrorKind::Config,
                            format!("condition on \"{col}\" needs a list of values"),
                        )
                    })?;
                    let rhs = match val {
                        CellValue::List { .. } => self.compile_cell(val)?,
                        other => format!("({})", self.compile_cell(other)?),
                    };
                    format!("{qcol} {kw} {rhs}")
                }
                op => {
                    let sym = match op {
                        FilterOp::Eq => "=",
                        FilterOp::Neq => "!=",
                        FilterOp::Lt => "<",
                        FilterOp::Lte => "<=",
                        FilterOp::Gt => ">",
                        FilterOp::Gte => ">=",
                        FilterOp::Like => "LIKE",
                        FilterOp::ILike => "ILIKE",
                        FilterOp::NotLike => "NOT LIKE",
                        FilterOp::NotILike => "NOT ILIKE",
                        FilterOp::In | FilterOp::NotIn | FilterOp::IsNull | FilterOp::IsNotNull => {
                            unreachable!()
                        }
                    };
                    let val = cond.value.as_ref().ok_or_else(|| {
                        AppError::new(
                            ErrorKind::Config,
                            format!("condition on \"{col}\" needs a value"),
                        )
                    })?;
                    format!("{qcol} {sym} {}", self.compile_cell(val)?)
                }
            };
            parts.push(expr);
        }
        Ok(Some(parts.join(joiner)))
    }
}

/// Bytes that can continue an identifier (non-ASCII bytes count, as PostgreSQL allows them).
fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$' || b >= 0x80
}

fn dollar_tag_end(bytes: &[u8], start: usize) -> Option<usize> {
    if start >= bytes.len() || bytes[start] != b'$' {
        return None;
    }
    let mut j = start + 1;
    if j < bytes.len() && bytes[j] == b'$' {
        return Some(j);
    }
    if j >= bytes.len() || !(bytes[j].is_ascii_alphabetic() || bytes[j] == b'_') {
        return None;
    }
    j += 1;
    while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
        j += 1;
    }
    if j < bytes.len() && bytes[j] == b'$' {
        Some(j)
    } else {
        None
    }
}

fn format_typed_param(decl: &WorkflowParam, value: &str) -> AppResult<String> {
    match decl.kind {
        ParamType::Number => {
            let t = value.trim();
            if !is_valid_number_literal(t) {
                return Err(AppError::new(
                    ErrorKind::Config,
                    format!(
                        "value \"{value}\" for number parameter \"{}\" is not a valid number",
                        decl.name
                    ),
                ));
            }
            Ok(t.to_string())
        }
        ParamType::Text | ParamType::FilePath | ParamType::Secret => quote_sql_literal(value),
    }
}

/// Compile a single [`WorkflowStep`] into inspectable SQL plus static warnings/problems.
pub fn compile_step(
    step: &WorkflowStep,
    params: &[WorkflowParam],
    mode: &CompileMode<'_>,
    scripts: Option<&dyn ScriptSource>,
) -> AppResult<CompiledStep> {
    let mut ctx = CompilerCtx::new(params, mode);
    ctx.step_name = step.name.clone();

    let sql = match &step.kind {
        StepKind::DeleteRows {
            schema,
            table,
            mode: del_mode,
        } => {
            let qt = qualified_table(schema, table)?;
            match del_mode {
                DeleteMode::DeleteWhere {
                    conditions,
                    all_rows,
                    combinator,
                } => match ctx.compile_where(conditions, *combinator)? {
                    Some(where_sql) => format!("DELETE FROM {qt}\nWHERE {where_sql};"),
                    None => {
                        ctx.check_unscoped(&qt, "Deletes", *all_rows);
                        format!("DELETE FROM {qt};")
                    }
                },
                DeleteMode::Truncate {
                    restart_identity,
                    cascade,
                } => {
                    let mut sql = format!("TRUNCATE TABLE {qt}");
                    if *restart_identity {
                        sql.push_str(" RESTART IDENTITY");
                    }
                    if *cascade {
                        sql.push_str(" CASCADE");
                    }
                    sql.push(';');
                    sql
                }
            }
        }

        StepKind::InsertRows {
            schema,
            table,
            columns,
            rows,
            on_conflict,
        } => {
            let qt = qualified_table(schema, table)?;
            if columns.is_empty() {
                return Err(AppError::new(
                    ErrorKind::Config,
                    format!("insert step \"{}\" needs at least one column", step.name),
                ));
            }
            if rows.is_empty() {
                return Err(AppError::new(
                    ErrorKind::Config,
                    format!("insert step \"{}\" needs at least one row", step.name),
                ));
            }
            let qcols: Vec<String> = columns
                .iter()
                .map(|c| {
                    let t = c.trim();
                    if t.is_empty() {
                        Err(AppError::new(
                            ErrorKind::Config,
                            format!("insert step \"{}\" has an empty column name", step.name),
                        ))
                    } else {
                        Ok(quote_ident_always(t))
                    }
                })
                .collect::<AppResult<Vec<_>>>()?;

            let mut row_sqls = Vec::with_capacity(rows.len());
            for (idx, row) in rows.iter().enumerate() {
                if row.len() != columns.len() {
                    return Err(AppError::new(
                        ErrorKind::Config,
                        format!(
                            "insert step \"{}\" row {} has {} value(s), expected {}",
                            step.name,
                            idx + 1,
                            row.len(),
                            columns.len()
                        ),
                    ));
                }
                let mut vals = Vec::with_capacity(row.len());
                for cell in row {
                    ctx.allow_null = true;
                    let compiled = ctx.compile_cell(cell);
                    ctx.allow_null = false;
                    vals.push(compiled?);
                }
                row_sqls.push(format!("  ({})", vals.join(", ")));
            }

            let mut sql = format!(
                "INSERT INTO {qt} ({})\nVALUES\n{}",
                qcols.join(", "),
                row_sqls.join(",\n")
            );
            match on_conflict {
                ConflictPolicy::Error => {}
                ConflictPolicy::DoNothing { columns: conf } => {
                    if conf.is_empty() {
                        sql.push_str("\nON CONFLICT DO NOTHING");
                    } else {
                        let qc: Vec<String> =
                            conf.iter().map(|c| quote_ident_always(c.trim())).collect();
                        sql.push_str(&format!("\nON CONFLICT ({}) DO NOTHING", qc.join(", ")));
                    }
                }
                ConflictPolicy::DoUpdate {
                    columns: conf,
                    update_columns,
                } => {
                    if conf.is_empty() {
                        return Err(AppError::new(
                            ErrorKind::Config,
                            format!(
                                "insert step \"{}\" uses ON CONFLICT DO UPDATE without conflict columns",
                                step.name
                            ),
                        ));
                    }
                    let qc: Vec<String> =
                        conf.iter().map(|c| quote_ident_always(c.trim())).collect();
                    let targets: Vec<&str> = if update_columns.is_empty() {
                        columns
                            .iter()
                            .map(|c| c.trim())
                            .filter(|c| !conf.iter().any(|cc| cc.trim() == *c))
                            .collect()
                    } else {
                        update_columns.iter().map(|c| c.trim()).collect()
                    };
                    if targets.is_empty() {
                        sql.push_str(&format!("\nON CONFLICT ({}) DO NOTHING", qc.join(", ")));
                    } else {
                        let sets: Vec<String> = targets
                            .into_iter()
                            .map(|c| {
                                let qi = quote_ident_always(c);
                                format!("{qi} = EXCLUDED.{qi}")
                            })
                            .collect();
                        sql.push_str(&format!(
                            "\nON CONFLICT ({}) DO UPDATE SET {}",
                            qc.join(", "),
                            sets.join(", ")
                        ));
                    }
                }
            }
            sql.push(';');
            sql
        }

        StepKind::UpdateMask {
            schema,
            table,
            conditions,
            all_rows,
            combinator,
            assignments,
        } => {
            let qt = qualified_table(schema, table)?;
            if assignments.is_empty() {
                return Err(AppError::new(
                    ErrorKind::Config,
                    format!(
                        "update/mask step \"{}\" needs at least one column transform",
                        step.name
                    ),
                ));
            }
            let mut sets = Vec::with_capacity(assignments.len());
            for a in assignments {
                let col = a.column.trim();
                if col.is_empty() {
                    return Err(AppError::new(
                        ErrorKind::Config,
                        format!(
                            "update/mask step \"{}\" has an empty column name",
                            step.name
                        ),
                    ));
                }
                let qcol = quote_ident_always(col);
                let rhs = match &a.transform {
                    MaskTransform::SyntheticEmail { domain, id_column } => {
                        let d = domain.trim();
                        let d = if d.is_empty() { "example.test" } else { d };
                        let suffix = quote_sql_literal(&format!("@{d}"))?;
                        match id_column
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            Some(id_col) => {
                                format!(
                                    "'user_' || {}::text || {suffix}",
                                    quote_ident_always(id_col)
                                )
                            }
                            None => {
                                format!("'user_' || substr(md5(ctid::text), 1, 12) || {suffix}")
                            }
                        }
                    }
                    MaskTransform::FixedValue { value } => ctx.compile_cell(value)?,
                    MaskTransform::SetNull => "NULL".into(),
                    MaskTransform::Sha256Hash { salt } => match salt {
                        Some(s) => {
                            let salt_sql = ctx.compile_cell(s)?;
                            format!(
                                "encode(sha256(convert_to(COALESCE({qcol}::text, '') || ({salt_sql})::text, 'UTF8')), 'hex')"
                            )
                        }
                        None => {
                            format!(
                                "encode(sha256(convert_to(COALESCE({qcol}::text, ''), 'UTF8')), 'hex')"
                            )
                        }
                    },
                    MaskTransform::CustomExpr { sql: expr } => {
                        let trimmed = expr.trim();
                        if trimmed.is_empty() {
                            return Err(AppError::new(
                                ErrorKind::Config,
                                format!("custom mask expression for column \"{col}\" is empty"),
                            ));
                        }
                        check_expression_safe(trimmed)?;
                        format!("({})", ctx.substitute_sql(trimmed)?)
                    }
                };
                sets.push(format!("  {qcol} = {rhs}"));
            }
            let mut sql = format!("UPDATE {qt}\nSET\n{}", sets.join(",\n"));
            match ctx.compile_where(conditions, *combinator)? {
                Some(where_sql) => sql.push_str(&format!("\nWHERE {where_sql}")),
                None => ctx.check_unscoped(&qt, "Updates", *all_rows),
            }
            sql.push(';');
            sql
        }

        StepKind::Sql { body } => {
            let raw = match body {
                SqlStepBody::Inline { sql } => sql.clone(),
                SqlStepBody::Library { script_id } => {
                    if let Some(src) = scripts {
                        src.load(script_id)?.content
                    } else {
                        format!("-- Linked library script: {script_id}")
                    }
                }
            };
            ctx.substitute_sql(&raw)?
        }

        StepKind::Verify { assertion } => match assertion {
            VerifyAssertion::RowCount {
                schema,
                table,
                conditions,
                combinator,
                ..
            }
            | VerifyAssertion::ZeroRows {
                schema,
                table,
                conditions,
                combinator,
            } => {
                let qt = qualified_table(schema, table)?;
                let mut sql = format!("SELECT count(*) FROM {qt}");
                if let Some(where_sql) = ctx.compile_where(conditions, *combinator)? {
                    sql.push_str(&format!("\nWHERE {where_sql}"));
                }
                sql.push(';');
                sql
            }
            VerifyAssertion::CustomSql { sql, .. } => {
                let trimmed = sql.trim();
                if trimmed.is_empty() {
                    return Err(AppError::new(
                        ErrorKind::Config,
                        format!("verify step \"{}\" has empty SQL", step.name),
                    ));
                }
                ctx.substitute_sql(trimmed)?
            }
        },
    };

    // Static SQL safety checks (skip placeholder-only unresolved library comment).
    let mut problems = std::mem::take(&mut ctx.problems);
    let check_sql = if matches!(mode, CompileMode::Template) {
        // Replace remaining {{param}} with a safe dummy literal so query::analyze parses cleanly.
        replace_template_placeholders_for_analysis(&sql, params)
    } else {
        sql.clone()
    };

    if pgwhy_core::scripts::has_meta_commands(&check_sql) {
        let cmds: Vec<String> = pgwhy_core::scripts::scan_meta_commands(&check_sql)
            .into_iter()
            .map(|m| format!("{} (line {})", m.command, m.line))
            .collect();
        problems.push(format!(
            "contains psql meta-commands, which pgWhy can't run: {}",
            cmds.join(", ")
        ));
    }
    let analysis = pgwhy_core::query::analyze(&check_sql);
    if !analysis.txn_control.is_empty() {
        problems.push(
            "contains explicit transaction control (BEGIN/COMMIT/ROLLBACK/SAVEPOINT); pgWhy manages the transaction".into(),
        );
    }
    if !analysis.copy_client.is_empty() {
        problems.push("uses COPY FROM STDIN / TO STDOUT, which needs psql".into());
    }
    if !analysis.unterminated.is_empty() {
        problems.push("ends inside an unterminated string, comment, or dollar-quoted body".into());
    }
    if !step.no_transaction && !step.is_verify() && analysis.needs_no_transaction_mode() {
        let reasons: Vec<String> = analysis
            .needs_no_transaction
            .iter()
            .map(|(_, why)| why.clone())
            .collect();
        problems.push(format!(
            "has statements that can't run inside a transaction ({}); enable \"Run without transaction\" on this step",
            reasons.join(", ")
        ));
    }

    Ok(CompiledStep {
        step_id: step.id.clone(),
        step_name: step.name.clone(),
        sql,
        no_transaction: step.no_transaction,
        is_verify: step.is_verify(),
        warnings: ctx.warnings,
        problems,
        referenced_params: ctx.referenced.into_iter().collect(),
    })
}

fn replace_template_placeholders_for_analysis(sql: &str, params: &[WorkflowParam]) -> String {
    let mut out = sql.to_string();
    for p in params {
        let needle = format!("{{{{{}}}}}", p.name);
        let dummy = match p.kind {
            ParamType::Number => "0",
            ParamType::Text | ParamType::FilePath | ParamType::Secret => "'__param__'",
        };
        out = out.replace(&needle, dummy);
    }
    out
}

/// Convert any visual step into an editable inline [`StepKind::Sql`] step, preserving `{{param}}`
/// references.
pub fn convert_step_to_sql(
    step: &WorkflowStep,
    params: &[WorkflowParam],
    scripts: Option<&dyn ScriptSource>,
) -> AppResult<WorkflowStep> {
    // A verify step's pass/fail assertion cannot be expressed as a plain SQL step (the SQL would
    // just run a count query that always succeeds), so converting would silently drop the check.
    if step.is_verify() {
        return Err(AppError::new(
            ErrorKind::Config,
            format!(
                "verify step \"{}\" cannot be converted to SQL because the assertion would be lost",
                step.name
            ),
        )
        .with_hint("edit the assertion directly (use a custom SQL assertion for full control)"));
    }
    let compiled = compile_step(step, params, &CompileMode::Template, scripts)?;
    Ok(WorkflowStep {
        id: step.id.clone(),
        name: step.name.clone(),
        enabled: step.enabled,
        no_transaction: step.no_transaction,
        kind: StepKind::Sql {
            body: SqlStepBody::Inline { sql: compiled.sql },
        },
    })
}

/// Compile every enabled step of a workflow in order.
pub fn compile_steps(
    steps: &[WorkflowStep],
    params: &[WorkflowParam],
    mode: &CompileMode<'_>,
    scripts: Option<&dyn ScriptSource>,
) -> AppResult<Vec<CompiledStep>> {
    let mut out = Vec::new();
    for step in steps {
        if !step.enabled {
            continue;
        }
        out.push(compile_step(step, params, mode, scripts)?);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params() -> Vec<WorkflowParam> {
        vec![
            WorkflowParam {
                name: "admin_email".into(),
                label: None,
                description: None,
                kind: ParamType::Text,
                required: true,
                default: Some("admin@test.local".into()),
            },
            WorkflowParam {
                name: "min_age".into(),
                label: None,
                description: None,
                kind: ParamType::Number,
                required: true,
                default: Some("18".into()),
            },
            WorkflowParam {
                name: "test_password".into(),
                label: None,
                description: None,
                kind: ParamType::Secret,
                required: true,
                default: None,
            },
        ]
    }

    #[test]
    fn compiles_delete_where_and_truncate() {
        let del = WorkflowStep {
            id: "s1".into(),
            name: "Delete users".into(),
            enabled: true,
            no_transaction: false,
            kind: StepKind::DeleteRows {
                schema: "public".into(),
                table: "users".into(),
                mode: DeleteMode::DeleteWhere {
                    conditions: vec![
                        Predicate {
                            column: "email".into(),
                            op: FilterOp::Neq,
                            value: Some(CellValue::Param {
                                name: "admin_email".into(),
                            }),
                        },
                        Predicate {
                            column: "deleted_at".into(),
                            op: FilterOp::IsNotNull,
                            value: None,
                        },
                    ],
                    all_rows: false,
                    combinator: LogicalOp::Or,
                },
            },
        };
        let empty = HashMap::new();
        let compiled = compile_step(
            &del,
            &params(),
            &CompileMode::Preview { values: &empty },
            None,
        )
        .unwrap();
        assert_eq!(
            compiled.sql,
            "DELETE FROM \"public\".\"users\"\nWHERE \"email\" != 'admin@test.local' OR \"deleted_at\" IS NOT NULL;"
        );
        assert!(compiled.problems.is_empty());

        let trunc = WorkflowStep {
            id: "s2".into(),
            name: "Truncate".into(),
            enabled: true,
            no_transaction: false,
            kind: StepKind::DeleteRows {
                schema: "public".into(),
                table: "sessions".into(),
                mode: DeleteMode::Truncate {
                    restart_identity: true,
                    cascade: true,
                },
            },
        };
        let compiled = compile_step(
            &trunc,
            &params(),
            &CompileMode::Preview { values: &empty },
            None,
        )
        .unwrap();
        assert_eq!(
            compiled.sql,
            "TRUNCATE TABLE \"public\".\"sessions\" RESTART IDENTITY CASCADE;"
        );
    }

    #[test]
    fn compiles_insert_rows_with_conflict_and_masks_secret_in_preview() {
        let ins = WorkflowStep {
            id: "s3".into(),
            name: "Seed users".into(),
            enabled: true,
            no_transaction: false,
            kind: StepKind::InsertRows {
                schema: "public".into(),
                table: "users".into(),
                columns: vec!["email".into(), "password_hash".into(), "is_admin".into()],
                rows: vec![vec![
                    CellValue::Param {
                        name: "admin_email".into(),
                    },
                    CellValue::Expr {
                        sql: "encode(sha256(convert_to({{test_password}}, 'UTF8')), 'hex')".into(),
                    },
                    CellValue::Bool { value: true },
                ]],
                on_conflict: ConflictPolicy::DoUpdate {
                    columns: vec!["email".into()],
                    update_columns: Vec::new(),
                },
            },
        };
        let empty = HashMap::new();
        let preview = compile_step(
            &ins,
            &params(),
            &CompileMode::Preview { values: &empty },
            None,
        )
        .unwrap();
        assert!(preview.sql.contains("'••••••••'"), "{}", preview.sql);
        assert!(
            preview
                .sql
                .contains("ON CONFLICT (\"email\") DO UPDATE SET \"password_hash\" = EXCLUDED.\"password_hash\", \"is_admin\" = EXCLUDED.\"is_admin\";"),
            "{}",
            preview.sql
        );

        let mut secrets = HashMap::new();
        secrets.insert("test_password".into(), Secret::new("s3cr'et"));
        let exec = compile_step(
            &ins,
            &params(),
            &CompileMode::Execute {
                values: &empty,
                secrets: &secrets,
            },
            None,
        )
        .unwrap();
        assert!(exec.sql.contains("'s3cr''et'"), "{}", exec.sql);
        assert!(!exec.sql.contains("••••••••"));
    }

    #[test]
    fn compiles_update_mask_and_rejects_sql_injection_in_numbers() {
        let mask = WorkflowStep {
            id: "s4".into(),
            name: "Mask".into(),
            enabled: true,
            no_transaction: false,
            kind: StepKind::UpdateMask {
                schema: "public".into(),
                table: "users".into(),
                conditions: vec![Predicate {
                    column: "age".into(),
                    op: FilterOp::Gte,
                    value: Some(CellValue::Param {
                        name: "min_age".into(),
                    }),
                }],
                all_rows: false,
                combinator: LogicalOp::And,
                assignments: vec![
                    MaskAssignment {
                        column: "email".into(),
                        transform: MaskTransform::SyntheticEmail {
                            domain: "test.local".into(),
                            id_column: Some("id".into()),
                        },
                    },
                    MaskAssignment {
                        column: "ssn".into(),
                        transform: MaskTransform::Sha256Hash { salt: None },
                    },
                    MaskAssignment {
                        column: "phone".into(),
                        transform: MaskTransform::SetNull,
                    },
                ],
            },
        };
        let empty = HashMap::new();
        let compiled = compile_step(
            &mask,
            &params(),
            &CompileMode::Preview { values: &empty },
            None,
        )
        .unwrap();
        assert!(compiled
            .sql
            .contains("\"email\" = 'user_' || \"id\"::text || '@test.local'"));
        assert!(compiled
            .sql
            .contains("encode(sha256(convert_to(COALESCE(\"ssn\"::text, ''), 'UTF8')), 'hex')"));
        assert!(compiled.sql.contains("\"phone\" = NULL"));
        assert!(compiled.sql.contains("WHERE \"age\" >= 18;"));

        let mut bad_vals = HashMap::new();
        bad_vals.insert("min_age".into(), "18; DROP TABLE users".into());
        let err = compile_step(
            &mask,
            &params(),
            &CompileMode::Preview { values: &bad_vals },
            None,
        )
        .unwrap_err();
        assert_eq!(err.kind, ErrorKind::Config);
    }

    #[test]
    fn convert_to_sql_preserves_parameter_placeholders() {
        let tpl = starter_templates();
        let wf = &tpl[0].workflow;
        let converted = convert_step_to_sql(&wf.steps[1], &wf.parameters, None).unwrap();
        match converted.kind {
            StepKind::Sql {
                body: SqlStepBody::Inline { sql },
            } => {
                assert!(sql.contains("{{test_password}}"), "{sql}");
                assert!(sql.contains("INSERT INTO \"public\".\"users\""), "{sql}");
            }
            other => panic!("expected inline sql, got {other:?}"),
        }
    }

    #[test]
    fn sql_substitution_ignores_comments_and_warns_inside_quotes() {
        let step = WorkflowStep {
            id: "s5".into(),
            name: "Custom SQL".into(),
            enabled: true,
            no_transaction: false,
            kind: StepKind::Sql {
                body: SqlStepBody::Inline {
                    sql:
                        "-- {{admin_email}} in comment\nSELECT '{{admin_email}}', {{admin_email}};"
                            .into(),
                },
            },
        };
        let empty = HashMap::new();
        let compiled = compile_step(
            &step,
            &params(),
            &CompileMode::Preview { values: &empty },
            None,
        )
        .unwrap();
        assert!(compiled.sql.starts_with("-- {{admin_email}} in comment\n"));
        assert!(compiled
            .sql
            .contains("SELECT '{{admin_email}}', 'admin@test.local';"));
        assert!(compiled.warnings.is_empty());
        assert_eq!(compiled.problems.len(), 1, "{:?}", compiled.problems);
        assert!(compiled.problems[0].contains("single-quoted"));
    }

    fn sql_step(sql: &str) -> WorkflowStep {
        WorkflowStep {
            id: "q".into(),
            name: "Q".into(),
            enabled: true,
            no_transaction: false,
            kind: StepKind::Sql {
                body: SqlStepBody::Inline { sql: sql.into() },
            },
        }
    }

    fn compile_preview(sql: &str) -> CompiledStep {
        let empty = HashMap::new();
        compile_step(
            &sql_step(sql),
            &params(),
            &CompileMode::Preview { values: &empty },
            None,
        )
        .unwrap()
    }

    #[test]
    fn placeholder_in_quoted_regions_is_blocking_in_every_mode() {
        let cases = [
            ("SELECT '{{admin_email}}';", "single-quoted"),
            ("SELECT E'{{admin_email}}';", "E'' string"),
            (
                "DO $$ BEGIN DELETE FROM t WHERE e = '{{admin_email}}'; END $$;",
                "dollar-quoted",
            ),
            (
                "DO $b$ BEGIN PERFORM {{admin_email}}; END $b$;",
                "dollar-quoted",
            ),
        ];
        let empty = HashMap::new();
        let secrets = HashMap::new();
        for (sql, what) in cases {
            for mode in [
                CompileMode::Template,
                CompileMode::Preview { values: &empty },
                CompileMode::Execute {
                    values: &empty,
                    secrets: &secrets,
                },
            ] {
                let c = compile_step(&sql_step(sql), &params(), &mode, None).unwrap();
                assert!(
                    c.problems.iter().any(|p| p.contains(what)),
                    "{sql}: {:?}",
                    c.problems
                );
            }
        }
        // Undeclared placeholder-looking text in quotes and unquoted use stay fine.
        assert!(compile_preview("SELECT '{{nope}}', {{admin_email}};")
            .problems
            .is_empty());
    }

    #[test]
    fn e_string_backslash_quote_does_not_terminate() {
        let c = compile_preview(r"SELECT E'it\'s',{{admin_email}};");
        assert!(c.sql.ends_with("'admin@test.local';"), "{}", c.sql);
        assert!(c.problems.is_empty(), "{:?}", c.problems);
        // Inside the same E string a placeholder after the escaped quote is still seen.
        let c = compile_preview(r"SELECT E'a\'{{admin_email}}';");
        assert!(c.problems.iter().any(|p| p.contains("E'' string")));
    }

    #[test]
    fn dollar_inside_identifier_is_not_a_quote_opener() {
        let c = compile_preview("SELECT a$b$ FROM t WHERE x = {{admin_email}};");
        assert!(c.sql.contains("x = 'admin@test.local'"), "{}", c.sql);
        assert!(c.problems.is_empty(), "{:?}", c.problems);
    }

    #[test]
    fn unset_optional_param_blocks_destructive_uses_but_not_insert_cells() {
        let mut ps = params();
        ps.push(WorkflowParam {
            name: "salt".into(),
            label: None,
            description: None,
            kind: ParamType::Text,
            required: false,
            default: None,
        });
        let empty = HashMap::new();
        let secrets = HashMap::new();
        let mode = CompileMode::Execute {
            values: &empty,
            secrets: &secrets,
        };
        let mask = WorkflowStep {
            id: "m".into(),
            name: "Mask users".into(),
            enabled: true,
            no_transaction: false,
            kind: StepKind::UpdateMask {
                schema: "public".into(),
                table: "users".into(),
                conditions: Vec::new(),
                all_rows: true,
                combinator: LogicalOp::And,
                assignments: vec![MaskAssignment {
                    column: "ssn".into(),
                    transform: MaskTransform::Sha256Hash {
                        salt: Some(CellValue::Param {
                            name: "salt".into(),
                        }),
                    },
                }],
            },
        };
        let err = compile_step(&mask, &ps, &mode, None).unwrap_err();
        assert!(err.message.contains("\"salt\"") && err.message.contains("Mask users"));

        let ins = WorkflowStep {
            id: "i".into(),
            name: "Seed".into(),
            enabled: true,
            no_transaction: false,
            kind: StepKind::InsertRows {
                schema: "public".into(),
                table: "t".into(),
                columns: vec!["a".into()],
                rows: vec![vec![CellValue::Param {
                    name: "salt".into(),
                }]],
                on_conflict: ConflictPolicy::Error,
            },
        };
        let c = compile_step(&ins, &ps, &mode, None).unwrap();
        assert!(c.sql.contains("(NULL)"), "{}", c.sql);
    }

    #[test]
    fn unscoped_delete_and_update_need_explicit_all_rows() {
        let empty = HashMap::new();
        let mode = CompileMode::Preview { values: &empty };
        for all_rows in [false, true] {
            let del = WorkflowStep {
                id: "d".into(),
                name: "Del".into(),
                enabled: true,
                no_transaction: false,
                kind: StepKind::DeleteRows {
                    schema: "public".into(),
                    table: "users".into(),
                    mode: DeleteMode::DeleteWhere {
                        conditions: Vec::new(),
                        all_rows,
                        combinator: LogicalOp::And,
                    },
                },
            };
            let c = compile_step(&del, &params(), &mode, None).unwrap();
            assert_eq!(c.problems.is_empty(), all_rows, "{:?}", c.problems);
            assert_eq!(c.warnings.len(), usize::from(all_rows));
        }
        // Legacy TOML without `all_rows` loads (and is flagged at compile time).
        let json = r#"{"kind":"delete_rows","schema":"public","table":"u","mode":"delete_where"}"#;
        let kind: StepKind = serde_json::from_str(json).unwrap();
        assert!(matches!(
            kind,
            StepKind::DeleteRows {
                mode: DeleteMode::DeleteWhere {
                    all_rows: false,
                    ..
                },
                ..
            }
        ));
    }

    #[test]
    fn literal_quoting_is_safe_without_standard_conforming_strings() {
        assert_eq!(quote_sql_literal("a'b").unwrap(), "'a''b'");
        assert_eq!(quote_sql_literal("a\\b").unwrap(), "E'a\\\\b'");
        assert_eq!(quote_sql_literal("a\\'b").unwrap(), "E'a\\\\''b'");
        assert_eq!(quote_sql_literal("end\\").unwrap(), "E'end\\\\'");
    }

    #[test]
    fn expression_cells_are_parenthesised_and_reject_escapes() {
        let empty = HashMap::new();
        let mk = |sql: &str| WorkflowStep {
            id: "w".into(),
            name: "W".into(),
            enabled: true,
            no_transaction: false,
            kind: StepKind::DeleteRows {
                schema: "".into(),
                table: "users".into(),
                mode: DeleteMode::DeleteWhere {
                    conditions: vec![Predicate {
                        column: "a".into(),
                        op: FilterOp::Eq,
                        value: Some(CellValue::Expr { sql: sql.into() }),
                    }],
                    all_rows: false,
                    combinator: LogicalOp::And,
                },
            },
        };
        let mode = CompileMode::Preview { values: &empty };
        let c = compile_step(&mk("1 OR 1=1"), &params(), &mode, None).unwrap();
        assert!(c.sql.contains("\"a\" = (1 OR 1=1)"), "{}", c.sql);
        assert!(c.sql.starts_with("DELETE FROM \"public\".\"users\""));
        for bad in ["1 -- x", "1 /* x */", "1; DROP TABLE t"] {
            assert!(
                compile_step(&mk(bad), &params(), &mode, None).is_err(),
                "{bad}"
            );
        }
        assert!(compile_step(&mk("';--;/*'"), &params(), &mode, None).is_ok());
    }

    #[test]
    fn convert_refuses_verify_steps() {
        let tpl = starter_templates();
        let wf = &tpl[0].workflow;
        let verify = wf.steps.iter().find(|s| s.is_verify()).unwrap();
        let err = convert_step_to_sql(verify, &wf.parameters, None).unwrap_err();
        assert_eq!(err.kind, ErrorKind::Config);
    }
}
