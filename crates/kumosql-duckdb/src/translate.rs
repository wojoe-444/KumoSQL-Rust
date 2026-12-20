//! BigQuery (GoogleSQL) to DuckDB: the SQL subset the DuckDB backend can run without changing what
//! the query means.
//!
//! This is an allowlist over the parsed statement, not a transpiler: every construct, function and
//! type that is not listed here is refused by name (`Err`), so a query never runs on DuckDB with a
//! different meaning than it has in BigQuery. What is translated:
//!
//! * `SELECT` (`DISTINCT`, `* EXCEPT/REPLACE`, `t.*`), `FROM` (tables, subqueries, `UNNEST(...) AS alias`,
//!   `INNER`, `LEFT`, `RIGHT`, `FULL` and `CROSS JOIN`, `ON`/`USING`), `WHERE`, `GROUP BY`
//!   (expressions, ordinals, `ALL`), `HAVING`, `QUALIFY`, named windows, `ORDER BY`, `LIMIT`/`OFFSET`,
//!   `WITH`, `UNION` / `INTERSECT` / `EXCEPT` with an explicit `ALL` or `DISTINCT`;
//! * operators, `CASE`, `CAST`/`SAFE_CAST`, `IN`, `BETWEEN`, `LIKE`, `IS [NOT] NULL/TRUE/FALSE`,
//!   `EXTRACT` of a few parts, array literals, array subscripts (`OFFSET`, `ORDINAL`, `SAFE_OFFSET`,
//!   `SAFE_ORDINAL`, `[i]`), scalar and `EXISTS` subqueries, and the functions in [`scalar`],
//!   [`aggregate`] and [`window`].
//!
//! Where DuckDB's own behaviour differs from BigQuery's for a construct that is translated, the
//! difference is closed in the SQL, not left in place:
//!
//! * a float literal is a `DOUBLE` (DuckDB reads `1.5` as `DECIMAL(2,1)`);
//! * `/` and `MOD` by zero raise an error (DuckDB returns infinity or `NULL`);
//! * `LIKE` uses `\` as its escape character, `\` and control characters in strings are exact;
//! * `SUBSTR` treats position 0 as 1; `LEFT` raises on a negative length (DuckDB drops trailing
//!   characters); `CONCAT` returns `NULL` for a `NULL` argument; `COUNTIF` counts true values;
//!   `STRING_AGG` joins with `,` by default;
//! * `SAFE_OFFSET` / `SAFE_ORDINAL` return `NULL` for negative indices (DuckDB wraps from the end);
//!   `OFFSET` / `ORDINAL` / `[i]` raise when out of bounds;
//! * `ORDER BY` puts `NULL`s first when ascending and last when descending (a session setting the
//!   runner makes, see `duckdb.rs`);
//! * `DAYOFWEEK` is 1 for Sunday;
//! * `CAST(x AS INT64)` rounds halves away from zero (DuckDB rounds them to even).
//!
//! Two entry points share the one translator. [`translate`] is the strict one `q run --duckdb`
//! uses on a person's query. [`translate_generated`] is for the SQL KumoSQL writes itself (data
//! profiles, reconciliation, key checks, join profiles); it also accepts the few constructs those
//! generators emit and that have a sound DuckDB form: `TABLESAMPLE SYSTEM`, `STRUCT(x AS name)`,
//! `TO_JSON_STRING`, `ARRAY_AGG(x IGNORE NULLS ORDER BY .. LIMIT n)`, `GREATEST`/`LEAST` and
//! `IS_NAN`/`IS_INF`. Anything else is still refused.
//!
//! The output is one line: strings with control characters use `E'..'` escapes, so the text can
//! never carry a line that starts with a DuckDB shell dot command.

use kumosql_sql::ast::*;

/// Why a query cannot run on DuckDB: what it uses that has no sound translation.
pub type Unsupported = String;

type Out = Result<String, Unsupported>;

fn no<T>(what: impl Into<String>) -> Result<T, Unsupported> {
    Err(what.into())
}

/// The DuckDB text of a person's query, or the reason there is none.
pub fn translate(statement: &Statement) -> Out {
    translate_as(statement, false)
}

/// The DuckDB text of a query KumoSQL generated itself: [`translate`] plus the few constructs
/// the generators write (see the module notes).
pub fn translate_generated(statement: &Statement) -> Out {
    translate_as(statement, true)
}

fn translate_as(statement: &Statement, generated: bool) -> Out {
    let Statement::Query(query) = statement else {
        return no("anything but a SELECT");
    };
    let text = Translator { generated }.query(query)?;
    if text.contains(['\n', '\r', '\0']) || text.len() > MAX_TEXT {
        return no("a query that is too large to translate");
    }
    Ok(text)
}

/// The most text a translation may produce (a guard against the denominators that are repeated).
const MAX_TEXT: usize = 4_000_000;

/// A name as a DuckDB quoted identifier.
pub fn quote_ident(name: &str) -> Result<String, Unsupported> {
    if name.is_empty() || name.contains(['\0', '\n', '\r']) || name.chars().any(char::is_control) {
        return no(format!("the name {name:?}"));
    }
    Ok(format!("\"{}\"", name.replace('"', "\"\"")))
}

/// A string as a DuckDB literal; one with control characters becomes an `E'..'` string, so the
/// literal never holds a raw line break.
pub fn string_literal(value: &str) -> Out {
    if value.contains('\0') {
        return no("a string with a NUL character");
    }
    if !value.chars().any(|c| c.is_control() || c == '\\') {
        return Ok(format!("'{}'", value.replace('\'', "''")));
    }
    let mut out = String::from("E'");
    for c in value.chars() {
        match c {
            '\'' => out.push_str("''"),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => {
                return no("a string with control characters other than tab and line breaks")
            }
            c => out.push(c),
        }
    }
    out.push('\'');
    Ok(out)
}

struct Translator {
    /// Also accept what KumoSQL's own query generators write.
    generated: bool,
}

impl Translator {
    // ------------------------------------------------------------------------ queries

    fn query(&self, query: &Query) -> Out {
        if !query.pipes.is_empty() {
            return no("pipe syntax (|>)");
        }
        let mut out = String::new();
        if let Some(with) = &query.with {
            if with.recursive {
                return no("WITH RECURSIVE");
            }
            let ctes: Result<Vec<String>, _> = with
                .ctes
                .iter()
                .map(|cte| {
                    Ok::<String, Unsupported>(format!(
                        "{} AS ({})",
                        quote_ident(&cte.name.value)?,
                        self.query(&cte.query)?
                    ))
                })
                .collect();
            out.push_str(&format!("WITH {} ", ctes?.join(", ")));
        }
        out.push_str(&self.set_expr(&query.body)?);
        if !query.order_by.is_empty() {
            out.push_str(&format!(
                " ORDER BY {}",
                self.order_by(&query.order_by, true)?
            ));
        }
        if let Some(limit) = &query.limit {
            out.push_str(&format!(" LIMIT {}", self.count(&limit.count, "LIMIT")?));
            if let Some(offset) = &limit.offset {
                out.push_str(&format!(" OFFSET {}", self.count(offset, "OFFSET")?));
            }
        }
        Ok(out)
    }

    /// A `LIMIT` or `OFFSET` count: an integer literal.
    fn count(&self, expr: &Expr, what: &str) -> Out {
        match expr.unnested() {
            Expr::Literal(Literal::Int(n)) if all_digits(n) => Ok(n.clone()),
            _ => no(format!("{what} with anything but an integer literal")),
        }
    }

    fn set_expr(&self, body: &SetExpr) -> Out {
        match body {
            SetExpr::Select(select) => self.select(select),
            SetExpr::Query(query) => Ok(format!("({})", self.query(query)?)),
            SetExpr::SetOperation {
                op,
                quantifier,
                mode,
                corresponding,
                left,
                right,
            } => {
                if mode.is_some() || corresponding.is_some() {
                    return no(
                        "set operations that match columns by name (CORRESPONDING, BY NAME)",
                    );
                }
                let quantifier = match quantifier {
                    SetQuantifier::All => "ALL",
                    SetQuantifier::Distinct => "DISTINCT",
                    SetQuantifier::None => return no("a set operation without ALL or DISTINCT"),
                };
                Ok(format!(
                    "{} {} {} {}",
                    self.set_expr(left)?,
                    op.keyword(),
                    quantifier,
                    self.set_expr(right)?
                ))
            }
            SetExpr::From(_) => no("pipe syntax (FROM ... |>)"),
        }
    }

    fn select(&self, select: &Select) -> Out {
        if select.select_as.is_some() {
            return no("SELECT AS STRUCT / AS VALUE");
        }
        let items: Result<Vec<String>, _> = select
            .projection
            .iter()
            .map(|i| self.select_item(i))
            .collect();
        let mut out = format!(
            "SELECT {}{}",
            if select.distinct { "DISTINCT " } else { "" },
            items?.join(", ")
        );
        if !select.from.is_empty() {
            let from: Result<Vec<String>, _> = select
                .from
                .iter()
                .map(|t| self.table_with_joins(t))
                .collect();
            out.push_str(&format!(" FROM {}", from?.join(", ")));
        }
        if let Some(filter) = &select.where_clause {
            out.push_str(&format!(" WHERE {}", self.expr(filter)?));
        }
        match &select.group_by {
            None => {}
            Some(GroupBy::All) => out.push_str(" GROUP BY ALL"),
            Some(GroupBy::Items(items)) => {
                let mut parts = Vec::new();
                for item in items {
                    match item {
                        GroupByItem::Expr(e) => parts.push(self.ordinal_or_expr(e)?),
                        _ => return no("GROUP BY ROLLUP, CUBE, GROUPING SETS or ()"),
                    }
                }
                out.push_str(&format!(" GROUP BY {}", parts.join(", ")));
            }
        }
        if let Some(having) = &select.having {
            out.push_str(&format!(" HAVING {}", self.expr(having)?));
        }
        if !select.window.is_empty() {
            let windows: Result<Vec<String>, _> = select
                .window
                .iter()
                .map(|w| {
                    Ok::<String, Unsupported>(format!(
                        "{} AS ({})",
                        quote_ident(&w.name.value)?,
                        self.window_spec(&w.spec)?
                    ))
                })
                .collect();
            out.push_str(&format!(" WINDOW {}", windows?.join(", ")));
        }
        if let Some(qualify) = &select.qualify {
            out.push_str(&format!(" QUALIFY {}", self.expr(qualify)?));
        }
        Ok(out)
    }

    fn wildcard_options(&self, options: &WildcardOptions) -> Out {
        let mut out = String::new();
        if !options.except.is_empty() {
            let names: Result<Vec<String>, _> = options
                .except
                .iter()
                .map(|i| quote_ident(&i.value))
                .collect();
            out.push_str(&format!(" EXCLUDE ({})", names?.join(", ")));
        }
        if !options.replace.is_empty() {
            let items: Result<Vec<String>, _> = options
                .replace
                .iter()
                .map(|r| {
                    let alias = r
                        .alias
                        .as_ref()
                        .ok_or_else(|| "REPLACE without AS".to_string())?;
                    Ok::<String, Unsupported>(format!(
                        "{} AS {}",
                        self.expr(&r.expr)?,
                        quote_ident(&alias.value)?
                    ))
                })
                .collect();
            out.push_str(&format!(" REPLACE ({})", items?.join(", ")));
        }
        Ok(out)
    }

    fn select_item(&self, item: &SelectItem) -> Out {
        match item {
            SelectItem::Expr { expr, alias } => {
                let text = self.expr(expr)?;
                match alias {
                    Some(alias) => Ok(format!("{text} AS {}", quote_ident(&alias.value)?)),
                    None => Ok(text),
                }
            }
            SelectItem::Wildcard(options) => Ok(format!("*{}", self.wildcard_options(options)?)),
            SelectItem::QualifiedWildcard { qualifier, options } => {
                let path = match qualifier {
                    Expr::Identifier(_) | Expr::CompoundIdentifier(_) => self.expr(qualifier)?,
                    _ => return no("a .* on anything but a table name"),
                };
                Ok(format!("{path}.*{}", self.wildcard_options(options)?))
            }
        }
    }

    fn order_by(&self, items: &[OrderByExpr], ordinals: bool) -> Out {
        let mut parts = Vec::new();
        for item in items {
            if item.collate.is_some() {
                return no("COLLATE");
            }
            let mut text = if ordinals {
                self.ordinal_or_expr(&item.expr)?
            } else {
                self.expr(&item.expr)?
            };
            match item.asc {
                Some(true) => text.push_str(" ASC"),
                Some(false) => text.push_str(" DESC"),
                None => {}
            }
            match item.nulls_first {
                Some(true) => text.push_str(" NULLS FIRST"),
                Some(false) => text.push_str(" NULLS LAST"),
                None => {}
            }
            parts.push(text);
        }
        Ok(parts.join(", "))
    }

    /// In `ORDER BY` and `GROUP BY` an integer literal is a column position, so it stays a bare
    /// number.
    fn ordinal_or_expr(&self, expr: &Expr) -> Out {
        match expr {
            Expr::Literal(Literal::Int(n)) if all_digits(n) => Ok(n.clone()),
            other => self.expr(other),
        }
    }

    // ---------------------------------------------------------------------------- FROM

    fn table_with_joins(&self, table: &TableWithJoins) -> Out {
        let mut out = self.table_factor(&table.relation)?;
        for join in &table.joins {
            if join.natural {
                return no("NATURAL JOIN");
            }
            let keyword = match join.kind {
                JoinKind::Inner => "INNER JOIN",
                JoinKind::Left => "LEFT JOIN",
                JoinKind::Right => "RIGHT JOIN",
                JoinKind::Full => "FULL JOIN",
                JoinKind::Cross => "CROSS JOIN",
            };
            out.push_str(&format!(
                " {keyword} {}",
                self.table_factor(&join.relation)?
            ));
            match (&join.constraint, join.kind) {
                (JoinConstraint::On(on), _) => out.push_str(&format!(" ON {}", self.expr(on)?)),
                (JoinConstraint::Using(columns), _) => {
                    let names: Result<Vec<String>, _> =
                        columns.iter().map(|c| quote_ident(&c.value)).collect();
                    out.push_str(&format!(" USING ({})", names?.join(", ")));
                }
                (JoinConstraint::None, JoinKind::Cross) => {}
                (JoinConstraint::None, JoinKind::Left)
                    if matches!(join.relation, TableFactor::Unnest { .. }) =>
                {
                    out.push_str(" ON TRUE");
                }
                (JoinConstraint::None, _) => return no("a join without ON or USING"),
            }
        }
        Ok(out)
    }

    /// `TABLESAMPLE SYSTEM (p PERCENT)` as DuckDB's Bernoulli sample of the same share. Only the
    /// generated queries sample, and only by percent; the result of a sample is random either way.
    fn sample(&self, sample: &Option<TableSample>) -> Out {
        let Some(sample) = sample else {
            return Ok(String::new());
        };
        if !self.generated {
            return no("TABLESAMPLE");
        }
        let share = match &sample.size {
            Expr::Literal(Literal::Int(text)) if all_digits(text) => text.clone(),
            Expr::Literal(Literal::Float(text)) if is_float_text(text) => text.clone(),
            _ => return no("TABLESAMPLE with anything but a number"),
        };
        if !sample.method.value.eq_ignore_ascii_case("SYSTEM") || sample.unit != SampleUnit::Percent
        {
            return no("this TABLESAMPLE");
        }
        Ok(format!(" TABLESAMPLE bernoulli ({share} PERCENT)"))
    }

    fn alias(&self, alias: &Option<Ident>) -> Out {
        match alias {
            Some(alias) => Ok(format!(" AS {}", quote_ident(&alias.value)?)),
            None => Ok(String::new()),
        }
    }

    fn table_factor(&self, factor: &TableFactor) -> Out {
        match factor {
            TableFactor::Table {
                name,
                alias,
                system_time,
                sample,
            } => {
                if system_time.is_some() {
                    return no("FOR SYSTEM_TIME AS OF");
                }
                let parts = name.parts();
                if parts.is_empty() {
                    return no("a table without a name");
                }
                let quoted: Result<Vec<String>, _> = parts.iter().map(|p| quote_ident(p)).collect();
                Ok(format!(
                    "{}{}{}",
                    quoted?.join("."),
                    self.alias(alias)?,
                    self.sample(sample)?
                ))
            }
            TableFactor::Derived {
                subquery,
                alias,
                sample,
            } => {
                if sample.is_some() {
                    return no("TABLESAMPLE");
                }
                Ok(format!("({}){}", self.query(subquery)?, self.alias(alias)?))
            }
            TableFactor::Unnest {
                array,
                alias,
                with_offset,
            } => {
                if with_offset.is_some() {
                    return no("UNNEST ... WITH OFFSET");
                }
                // BigQuery names the element column by the alias; DuckDB names the table, so the
                // alias is the column and the table gets a name of its own
                let alias = alias
                    .as_ref()
                    .ok_or_else(|| "UNNEST without an alias".to_string())?;
                let column = quote_ident(&alias.value)?;
                let table = quote_ident(&format!("kumo_unnest_{}", alias.value))?;
                Ok(format!(
                    "UNNEST({}) AS {table}({column})",
                    self.expr(array)?
                ))
            }
            TableFactor::TableFunction { function, .. } => {
                no(format!("the table function {}", function.name.dotted()))
            }
            TableFactor::NestedJoin { .. } => no("a parenthesized join"),
            TableFactor::Pivot { .. } => no("PIVOT"),
            TableFactor::Unpivot { .. } => no("UNPIVOT"),
            TableFactor::MatchRecognize { .. } => no("MATCH_RECOGNIZE"),
            TableFactor::Align { .. } => no("ALIGN"),
        }
    }

    // ------------------------------------------------------------------------- expressions

    fn expr(&self, expr: &Expr) -> Out {
        match expr {
            Expr::Identifier(ident) => quote_ident(&ident.value),
            Expr::CompoundIdentifier(parts) => {
                let quoted: Result<Vec<String>, _> =
                    parts.iter().map(|p| quote_ident(&p.value)).collect();
                Ok(quoted?.join("."))
            }
            Expr::Literal(literal) => self.literal(literal),
            Expr::Parameter(_) => no("query parameters (@name, ?)"),
            Expr::Nested(inner) => Ok(format!("({})", self.expr(inner)?)),
            Expr::UnaryOp { op, expr } => {
                let symbol = match op {
                    UnaryOperator::Not => "NOT ",
                    UnaryOperator::Minus => "-",
                    UnaryOperator::Plus => "+",
                    UnaryOperator::BitNot => "~",
                };
                Ok(format!("({symbol}{})", self.expr(expr)?))
            }
            Expr::BinaryOp { left, op, right } => self.binary(left, *op, right),
            Expr::IsNull { expr, negated } => Ok(format!(
                "({} IS {}NULL)",
                self.expr(expr)?,
                if *negated { "NOT " } else { "" }
            )),
            Expr::IsBool {
                expr,
                value,
                negated,
            } => {
                let not = if *negated { "NOT " } else { "" };
                let what = match value {
                    Some(true) => "TRUE",
                    Some(false) => "FALSE",
                    None => "NULL",
                };
                Ok(format!("({} IS {not}{what})", self.expr(expr)?))
            }
            Expr::IsDistinctFrom {
                left,
                right,
                negated,
            } => Ok(format!(
                "({} IS {}DISTINCT FROM {})",
                self.expr(left)?,
                if *negated { "NOT " } else { "" },
                self.expr(right)?
            )),
            Expr::InList {
                expr,
                list,
                negated,
            } => {
                let items: Result<Vec<String>, _> = list.iter().map(|e| self.expr(e)).collect();
                Ok(format!(
                    "({} {}IN ({}))",
                    self.expr(expr)?,
                    if *negated { "NOT " } else { "" },
                    items?.join(", ")
                ))
            }
            Expr::InSubquery {
                expr,
                subquery,
                negated,
            } => Ok(format!(
                "({} {}IN ({}))",
                self.expr(expr)?,
                if *negated { "NOT " } else { "" },
                self.query(subquery)?
            )),
            Expr::InUnnest { .. } => no("IN UNNEST"),
            Expr::Between {
                expr,
                negated,
                low,
                high,
            } => Ok(format!(
                "({} {}BETWEEN {} AND {})",
                self.expr(expr)?,
                if *negated { "NOT " } else { "" },
                self.expr(low)?,
                self.expr(high)?
            )),
            Expr::Like {
                expr,
                negated,
                pattern,
            } => Ok(format!(
                "({} {}LIKE {} ESCAPE '\\')",
                self.expr(expr)?,
                if *negated { "NOT " } else { "" },
                self.expr(pattern)?
            )),
            Expr::LikeQuantified { .. } => no("LIKE ANY / SOME / ALL"),
            Expr::Case {
                operand,
                branches,
                else_result,
            } => {
                let mut out = String::from("CASE");
                if let Some(operand) = operand {
                    out.push_str(&format!(" {}", self.expr(operand)?));
                }
                for branch in branches {
                    out.push_str(&format!(
                        " WHEN {} THEN {}",
                        self.expr(&branch.condition)?,
                        self.expr(&branch.result)?
                    ));
                }
                if let Some(other) = else_result {
                    out.push_str(&format!(" ELSE {}", self.expr(other)?));
                }
                out.push_str(" END");
                Ok(out)
            }
            Expr::Cast {
                expr,
                data_type,
                safe,
                format,
                time_zone,
            } => {
                if format.is_some() {
                    return no("CAST ... FORMAT");
                }
                if time_zone.is_some() {
                    return no("CAST ... AT TIME ZONE");
                }
                let cast = if *safe { "TRY_CAST" } else { "CAST" };
                let value = self.expr(expr)?;
                if *data_type == DataType::Int64 {
                    // DuckDB rounds a float's halves to even (2.5 is 2), BigQuery away from zero (3);
                    // going through DECIMAL(38, 0) rounds away from zero and keeps every INT64 exact
                    return Ok(format!(
                        "{cast}({cast}({value} AS DECIMAL(38, 0)) AS BIGINT)"
                    ));
                }
                Ok(format!("{cast}({value} AS {})", self.data_type(data_type)?))
            }
            Expr::Extract {
                part,
                expr,
                time_zone,
            } => {
                if time_zone.is_some() {
                    return no("EXTRACT ... AT TIME ZONE");
                }
                self.extract(part, expr)
            }
            Expr::Struct { fields, typed } if self.generated && typed.is_none() => {
                let mut seen: Vec<String> = Vec::new();
                let mut parts = Vec::new();
                for field in fields {
                    let alias = field
                        .alias
                        .as_ref()
                        .ok_or_else(|| "STRUCT values with an unnamed field".to_string())?;
                    if seen.iter().any(|s| s.eq_ignore_ascii_case(&alias.value)) {
                        return no("STRUCT values with a repeated field name");
                    }
                    seen.push(alias.value.clone());
                    parts.push(format!(
                        "{} := {}",
                        quote_ident(&alias.value)?,
                        self.expr(&field.expr)?
                    ));
                }
                if parts.is_empty() {
                    return no("STRUCT values without fields");
                }
                Ok(format!("struct_pack({})", parts.join(", ")))
            }
            Expr::Struct { .. } | Expr::Tuple(_) => no("STRUCT values"),
            Expr::Array {
                elements,
                element_type,
                ..
            } => {
                if element_type.is_some() {
                    return no("a typed array literal");
                }
                let items: Result<Vec<String>, _> = elements.iter().map(|e| self.expr(e)).collect();
                Ok(format!("[{}]", items?.join(", ")))
            }
            Expr::ArraySubquery(_) => no("ARRAY(SELECT ...)"),
            Expr::Subscript { expr, kind, index } => self.subscript(expr, *kind, index),
            Expr::FieldAccess { expr, field } => Ok(format!(
                "struct_extract({}, {})",
                self.expr(expr)?,
                string_literal(&field.value)?
            )),
            Expr::Function(function) => self.function(function),
            Expr::Subquery(query) => Ok(format!("({})", self.query(query)?)),
            Expr::Exists(query) => Ok(format!("EXISTS ({})", self.query(query)?)),
            Expr::ScalarWith { .. } => no("WITH(...) expressions"),
            Expr::Lambda { .. } => no("lambda expressions"),
            Expr::NamedArg { .. } => no("named arguments (name => value)"),
            Expr::Default => no("DEFAULT"),
        }
    }

    fn literal(&self, literal: &Literal) -> Out {
        match literal {
            Literal::Null => Ok("NULL".into()),
            Literal::Bool(true) => Ok("TRUE".into()),
            Literal::Bool(false) => Ok("FALSE".into()),
            Literal::Int(n) if all_digits(n) => Ok(n.clone()),
            Literal::Int(_) => no("a hexadecimal integer literal"),
            // BigQuery reads 1.5 as FLOAT64; DuckDB would read it as DECIMAL(2,1)
            Literal::Float(text) if is_float_text(text) => Ok(format!("CAST('{text}' AS DOUBLE)")),
            Literal::Float(_) => no("this float literal"),
            Literal::Numeric(text) => {
                Ok(format!("CAST({} AS DECIMAL(38, 9))", string_literal(text)?))
            }
            Literal::BigNumeric(_) => no("BIGNUMERIC"),
            Literal::String(s) => string_literal(&s.value),
            Literal::Bytes(b) => {
                let hex: String = b.value.iter().map(|byte| format!("{byte:02x}")).collect();
                Ok(format!("from_hex('{hex}')"))
            }
            Literal::Date(text) => Ok(format!("CAST({} AS DATE)", string_literal(text)?)),
            Literal::Datetime(text) => Ok(format!("CAST({} AS TIMESTAMP)", string_literal(text)?)),
            Literal::Time(text) => Ok(format!("CAST({} AS TIME)", string_literal(text)?)),
            // the session time zone is UTC, as BigQuery's default
            Literal::Timestamp(text) => {
                Ok(format!("CAST({} AS TIMESTAMPTZ)", string_literal(text)?))
            }
            Literal::Interval(_) => no("INTERVAL values"),
            Literal::Json(_) => no("JSON literals"),
            Literal::Range { .. } => no("RANGE values"),
        }
    }

    fn binary(&self, left: &Expr, op: BinaryOperator, right: &Expr) -> Out {
        let (l, r) = (self.expr(left)?, self.expr(right)?);
        Ok(match op {
            BinaryOperator::Divide => format!("({l} / {})", nonzero(&r, right)),
            BinaryOperator::BitXor => format!("xor({l}, {r})"),
            BinaryOperator::NotEq => format!("({l} <> {r})"),
            other => format!("({l} {} {r})", other.as_str()),
        })
    }

    fn extract(&self, part: &Expr, expr: &Expr) -> Out {
        let Expr::Identifier(part) = part else {
            return no("EXTRACT of this part");
        };
        let value = self.expr(expr)?;
        let name = part.value.to_ascii_uppercase();
        Ok(match name.as_str() {
            "YEAR" | "MONTH" | "DAY" | "HOUR" | "MINUTE" | "SECOND" | "QUARTER" | "DAYOFYEAR" => {
                format!("extract({} FROM {value})", name.to_ascii_lowercase())
            }
            // DuckDB counts the days from Sunday = 0, BigQuery from Sunday = 1
            "DAYOFWEEK" => format!("(extract(dow FROM {value}) + 1)"),
            _ => return no(format!("EXTRACT({name} FROM ...)")),
        })
    }

    fn data_type(&self, data_type: &DataType) -> Out {
        Ok(match data_type {
            DataType::Int64 => "BIGINT".into(),
            DataType::Float64 => "DOUBLE".into(),
            DataType::Numeric(None) => "DECIMAL(38, 9)".into(),
            DataType::Numeric(Some((precision, scale))) if *precision >= 1 && *precision <= 38 => {
                format!("DECIMAL({precision}, {})", scale.unwrap_or(0))
            }
            DataType::Numeric(_) => return no("this NUMERIC precision"),
            DataType::BigNumeric(_) => return no("BIGNUMERIC"),
            DataType::Bool => "BOOLEAN".into(),
            DataType::String(_) => "VARCHAR".into(),
            DataType::Bytes(_) => "BLOB".into(),
            DataType::Date => "DATE".into(),
            DataType::Datetime => "TIMESTAMP".into(),
            DataType::Time => "TIME".into(),
            DataType::Timestamp => "TIMESTAMPTZ".into(),
            DataType::Array(element) => format!("{}[]", self.data_type(element)?),
            other => {
                return no(format!(
                    "the type {}",
                    kumosql_sql::printer::data_type_to_sql(other)
                ))
            }
        })
    }

    // ------------------------------------------------------------------------- functions

    fn args(&self, function: &Function) -> Result<Vec<String>, Unsupported> {
        function
            .args
            .iter()
            .map(|arg| match arg {
                FunctionArg::Expr(e) => self.expr(e),
                _ => no("a TABLE or MODEL argument"),
            })
            .collect()
    }

    fn function(&self, function: &Function) -> Out {
        let name = function.upper_name();
        if self.generated && name == "ARRAY_AGG" {
            return self.array_agg(function);
        }
        let plain = function
            .args
            .iter()
            .all(|a| matches!(a, FunctionArg::Expr(_)));
        let star = matches!(function.args.as_slice(), [FunctionArg::Wildcard]);
        if function.limit.is_some() {
            return no(format!("{name} ... LIMIT"));
        }
        if function.having.is_some() {
            return no(format!("{name} ... HAVING MAX/MIN"));
        }
        let over = match &function.over {
            None => None,
            Some(WindowType::Named(ident)) => Some(quote_ident(&ident.value)?),
            Some(WindowType::Spec(spec)) => Some(format!("({})", self.window_spec(spec)?)),
        };
        let nulls = match function.null_treatment {
            None => "",
            Some(NullTreatment::IgnoreNulls) => " IGNORE NULLS",
            Some(NullTreatment::RespectNulls) => " RESPECT NULLS",
        };
        let with_over = |call: String| match &over {
            Some(window) => format!("{call} OVER {window}"),
            None => call,
        };
        if function.no_parens
            || (function.args.is_empty()
                && matches!(
                    name.as_str(),
                    "CURRENT_DATE" | "CURRENT_DATETIME" | "CURRENT_TIMESTAMP"
                ))
        {
            if over.is_some()
                || !nulls.is_empty()
                || !function.order_by.is_empty()
                || function.distinct
            {
                return no(format!("{name} in this form"));
            }
            return match name.as_str() {
                "CURRENT_DATE" => Ok("current_date".into()),
                "CURRENT_DATETIME" => Ok("CAST(current_timestamp AS TIMESTAMP)".into()),
                "CURRENT_TIMESTAMP" => Ok("current_timestamp".into()),
                _ => no(format!("{name} without parentheses")),
            };
        }
        if matches!(name.as_str(), "CURRENT_DATE" | "CURRENT_DATETIME") {
            if over.is_some()
                || !nulls.is_empty()
                || !function.order_by.is_empty()
                || function.distinct
            {
                return no(format!("{name} in this form"));
            }
            return self.current_with_tz(&name, function);
        }
        if matches!(
            name.as_str(),
            "DATE_ADD"
                | "DATE_SUB"
                | "DATETIME_ADD"
                | "DATETIME_SUB"
                | "TIMESTAMP_ADD"
                | "TIMESTAMP_SUB"
        ) {
            if over.is_some()
                || !nulls.is_empty()
                || !function.order_by.is_empty()
                || function.distinct
            {
                return no(format!("{name} in this form"));
            }
            return self.date_add_sub(&name, function);
        }
        let order_by = if function.order_by.is_empty() {
            String::new()
        } else {
            format!(" ORDER BY {}", self.order_by(&function.order_by, false)?)
        };
        let distinct = if function.distinct { "DISTINCT " } else { "" };

        // aggregates
        if let Some(duck) = aggregate(&name) {
            if star && name == "COUNT" {
                return Ok(with_over("count(*)".into()));
            }
            if !plain {
                return no(format!("{name} with this argument"));
            }
            let mut args = self.args(function)?;
            if name == "STRING_AGG" {
                match args.len() {
                    1 => args.push("','".into()),
                    2 => {}
                    _ => return no("STRING_AGG with this many arguments"),
                }
            } else if args.len() != 1 {
                return no(format!("{name} with {} arguments", args.len()));
            }
            if !order_by.is_empty() && name != "STRING_AGG" {
                return no(format!("{name} ... ORDER BY"));
            }
            if function.distinct && !order_by.is_empty() {
                return no(format!("{name}(DISTINCT ... ORDER BY ...)"));
            }
            return Ok(with_over(format!(
                "{duck}({distinct}{}{nulls}{order_by})",
                args.join(", ")
            )));
        }
        if name == "COUNTIF" {
            let args = self.args(function)?;
            if over.is_some() || function.distinct || args.len() != 1 {
                return no("COUNTIF in this form");
            }
            return Ok(format!("count(*) FILTER (WHERE {})", args[0]));
        }
        if !function.order_by.is_empty() || function.distinct {
            return no(format!("{name} with DISTINCT or ORDER BY"));
        }
        if !plain {
            return no(format!("{name} with this argument"));
        }
        let args = self.args(function)?;
        if let Some((duck, min, max)) = window(&name) {
            if over.is_none() {
                return no(format!("{name} without OVER"));
            }
            check_arity(&name, &args, min, max)?;
            return Ok(with_over(format!("{duck}({}{nulls})", args.join(", "))));
        }
        if over.is_some() || !nulls.is_empty() {
            return no(format!("{name} with OVER or IGNORE NULLS"));
        }
        self.scalar(&name, &args, function)
    }

    /// `ARRAY_AGG(x IGNORE NULLS [ORDER BY ..] [LIMIT n])`: the non-NULL values in order, the first
    /// `n` of them; NULL when there are none, as BigQuery. Without IGNORE NULLS BigQuery raises for
    /// a NULL element, which has no equivalent here.
    fn array_agg(&self, function: &Function) -> Out {
        let [FunctionArg::Expr(arg)] = function.args.as_slice() else {
            return no("ARRAY_AGG with this argument");
        };
        if function.over.is_some()
            || function.distinct
            || function.having.is_some()
            || function.null_treatment != Some(NullTreatment::IgnoreNulls)
        {
            return no(
                "ARRAY_AGG in this form (only ARRAY_AGG(x IGNORE NULLS [ORDER BY ..] [LIMIT n]))",
            );
        }
        let value = self.expr(arg)?;
        let order = if function.order_by.is_empty() {
            String::new()
        } else {
            format!(" ORDER BY {}", self.order_by(&function.order_by, false)?)
        };
        let list = format!("list({value}{order}) FILTER (WHERE ({value} IS NOT NULL))");
        match &function.limit {
            Some(limit) => Ok(format!(
                "list_slice({list}, 1, {})",
                self.count(limit, "ARRAY_AGG ... LIMIT")?
            )),
            None => Ok(list),
        }
    }

    fn scalar(&self, name: &str, args: &[String], function: &Function) -> Out {
        if let Some((duck, min, max)) = scalar(name) {
            check_arity(name, args, min, max)?;
            return Ok(format!("{duck}({})", args.join(", ")));
        }
        if self.generated {
            if let Some(text) = generated_scalar(name, args)? {
                return Ok(text);
            }
        }
        let exprs: Vec<&Expr> = function
            .args
            .iter()
            .filter_map(|a| match a {
                FunctionArg::Expr(e) => Some(e),
                _ => None,
            })
            .collect();
        match name {
            "IFNULL" => {
                check_arity(name, args, 2, 2)?;
                Ok(format!("coalesce({}, {})", args[0], args[1]))
            }
            "IF" => {
                check_arity(name, args, 3, 3)?;
                Ok(format!(
                    "CASE WHEN {} THEN {} ELSE {} END",
                    args[0], args[1], args[2]
                ))
            }
            "SAFE_DIVIDE" => {
                check_arity(name, args, 2, 2)?;
                Ok(format!("({} / NULLIF({}, 0))", args[0], args[1]))
            }
            "MOD" => {
                check_arity(name, args, 2, 2)?;
                Ok(format!("({} % {})", args[0], nonzero(&args[1], exprs[1])))
            }
            // a NULL argument makes the result NULL in BigQuery; DuckDB's concat skips it
            "CONCAT" => {
                if args.is_empty() {
                    return no("CONCAT without arguments");
                }
                Ok(format!("({})", args.join(" || ")))
            }
            // BigQuery reads position 0 as 1; DuckDB shifts the window instead
            "SUBSTR" | "SUBSTRING" => {
                check_arity(name, args, 2, 3)?;
                let position = format!("CASE WHEN {0} = 0 THEN 1 ELSE {0} END", args[1]);
                let mut call = vec![args[0].clone(), position];
                call.extend(args.get(2).cloned());
                Ok(format!("substring({})", call.join(", ")))
            }
            "LPAD" | "RPAD" => {
                check_arity(name, args, 2, 3)?;
                let mut call = args.to_vec();
                if call.len() == 2 {
                    call.push("' '".into());
                }
                Ok(format!(
                    "{}({})",
                    name.to_ascii_lowercase(),
                    call.join(", ")
                ))
            }
            "DATE_DIFF" => {
                check_arity(name, args, 3, 3)?;
                let Some(Expr::Identifier(part)) = exprs.get(2).map(|e| e.unnested()) else {
                    return no("DATE_DIFF with this part");
                };
                let part = part.value.to_ascii_lowercase();
                if !matches!(part.as_str(), "day" | "month" | "quarter" | "year") {
                    return no(format!("DATE_DIFF by {}", part.to_ascii_uppercase()));
                }
                Ok(format!("date_diff('{part}', {}, {})", args[1], args[0]))
            }
            "DATETIME_DIFF" => {
                check_arity(name, args, 3, 3)?;
                let Some(Expr::Identifier(part)) = exprs.get(2).map(|e| e.unnested()) else {
                    return no("DATETIME_DIFF with this part");
                };
                let part = part.value.to_ascii_lowercase();
                if !matches!(
                    part.as_str(),
                    "microsecond"
                        | "millisecond"
                        | "second"
                        | "minute"
                        | "hour"
                        | "day"
                        | "month"
                        | "quarter"
                        | "year"
                ) {
                    return no(format!("DATETIME_DIFF by {}", part.to_ascii_uppercase()));
                }
                Ok(format!(
                    "date_diff('{part}', CAST({} AS TIMESTAMP), CAST({} AS TIMESTAMP))",
                    args[1], args[0]
                ))
            }
            // BigQuery raises for a negative length; DuckDB drops trailing characters
            "LEFT" => {
                check_arity(name, args, 2, 2)?;
                let length = match exprs.get(1).map(|e| e.unnested()) {
                    Some(Expr::Literal(Literal::Int(n))) if all_digits(n) => args[1].clone(),
                    _ => {
                        if args[0]
                            .len()
                            .saturating_add(args[1].len().saturating_mul(2))
                            > MAX_TEXT
                        {
                            return no("a query that is too large to translate");
                        }
                        format!(
                            "CASE WHEN {} < 0 THEN error('LEFT length cannot be negative') ELSE {} END",
                            args[1], args[1]
                        )
                    }
                };
                Ok(format!("left({}, {length})", args[0]))
            }
            "DATE" => match args.len() {
                1 => Ok(format!("CAST({} AS DATE)", args[0])),
                2 => no("DATE with a time zone argument"),
                3 => Ok(format!("make_date({}, {}, {})", args[0], args[1], args[2])),
                n => no(format!("DATE with {n} arguments")),
            },
            "DATETIME" => match args.len() {
                1 => Ok(format!("CAST({} AS TIMESTAMP)", args[0])),
                6 => Ok(format!(
                    "make_timestamp({}, {}, {}, {}, {}, CAST({} AS DOUBLE))",
                    args[0], args[1], args[2], args[3], args[4], args[5]
                )),
                n => no(format!("DATETIME with {n} arguments")),
            },
            "TIMESTAMP" => match args.len() {
                1 => Ok(format!("CAST({} AS TIMESTAMPTZ)", args[0])),
                2 => no("TIMESTAMP with a time zone argument"),
                n => no(format!("TIMESTAMP with {n} arguments")),
            },
            // BigQuery replaces all matches; DuckDB replaces only the first without 'g'.
            "REGEXP_REPLACE" => {
                check_arity(name, args, 3, 3)?;
                Ok(format!(
                    "regexp_replace({}, {}, {}, 'g')",
                    args[0], args[1], args[2]
                ))
            }
            _ => no(format!("the function {}", function.name.dotted())),
        }
    }

    /// BigQuery array subscripts mapped to DuckDB's 1-based `list_extract`:
    /// - `SAFE_OFFSET` / `SAFE_ORDINAL` return `NULL` out of bounds (negative indices are guarded
    ///   because DuckDB counts them from the end);
    /// - `OFFSET` / `ORDINAL` / plain `[i]` raise on out-of-bounds, returning `NULL` only when the
    ///   array or index itself is `NULL`.
    fn subscript(&self, array_expr: &Expr, kind: SubscriptKind, index_expr: &Expr) -> Out {
        if kind == SubscriptKind::Plain
            && matches!(
                index_expr.unnested(),
                Expr::Literal(
                    Literal::String(_)
                        | Literal::Bytes(_)
                        | Literal::Bool(_)
                        | Literal::Date(_)
                        | Literal::Datetime(_)
                        | Literal::Time(_)
                        | Literal::Timestamp(_)
                        | Literal::Interval(_)
                        | Literal::Json(_)
                        | Literal::Range { .. }
                        | Literal::Float(_)
                        | Literal::Numeric(_)
                        | Literal::BigNumeric(_),
                )
            )
        {
            return no("array subscript with a non-integer index");
        }
        let array = self.expr(array_expr)?;
        let index = self.expr(index_expr)?;
        let (first, shift, cmp) = match kind {
            SubscriptKind::SafeOffset | SubscriptKind::Offset | SubscriptKind::Plain => {
                (0, " + 1", ">=")
            }
            SubscriptKind::SafeOrdinal | SubscriptKind::Ordinal => (1, "", ">"),
        };
        match kind {
            SubscriptKind::SafeOffset | SubscriptKind::SafeOrdinal => {
                if array.len().saturating_add(index.len().saturating_mul(2)) > MAX_TEXT {
                    return no("a query that is too large to translate");
                }
                Ok(format!(
                    "CASE WHEN {index} < {first} THEN NULL ELSE list_extract({array}, {index}{shift}) END"
                ))
            }
            SubscriptKind::Offset | SubscriptKind::Ordinal | SubscriptKind::Plain => {
                if array
                    .len()
                    .saturating_mul(3)
                    .saturating_add(index.len().saturating_mul(3))
                    > MAX_TEXT
                {
                    return no("a query that is too large to translate");
                }
                Ok(format!(
                    "CASE WHEN {array} IS NULL OR {index} IS NULL THEN NULL WHEN {index} < {first} OR {index} {cmp} len({array}) THEN error('array subscript out of bounds') ELSE list_extract({array}, {index}{shift}) END"
                ))
            }
        }
    }

    /// `CURRENT_DATE(tz)` / `CURRENT_DATETIME(tz)` for a string-literal time zone.
    fn current_with_tz(&self, name: &str, function: &Function) -> Out {
        let [FunctionArg::Expr(tz_expr)] = function.args.as_slice() else {
            return no(format!("{name} with {} arguments", function.args.len()));
        };
        let Expr::Literal(Literal::String(tz)) = tz_expr.unnested() else {
            return no(format!("{name} with a non-literal time zone argument"));
        };
        if tz.value.is_empty() || tz.value.chars().any(char::is_control) {
            return no(format!("{name} with an invalid time zone argument"));
        }
        let target = if name == "CURRENT_DATE" {
            "DATE"
        } else {
            "TIMESTAMP"
        };
        let tz_sql = string_literal(&tz.value)?;
        Ok(format!(
            "CAST((current_timestamp AT TIME ZONE {tz_sql}) AS {target})"
        ))
    }

    fn date_add_sub(&self, name: &str, function: &Function) -> Out {
        let [FunctionArg::Expr(value_expr), FunctionArg::Expr(interval_expr)] =
            function.args.as_slice()
        else {
            return no(format!("{name} with {} arguments", function.args.len()));
        };
        let Expr::Literal(Literal::Interval(interval)) = interval_expr.unnested() else {
            return no(format!("{name} requires an INTERVAL argument"));
        };
        if interval.trailing.is_some() {
            return no(format!("{name} with a compound INTERVAL"));
        }
        let value = self.expr(value_expr)?;
        let amount = self.expr(&interval.value)?;
        let part = interval.leading.to_ascii_uppercase();
        let (target_type, allow_time_parts, allow_month_year) = match name {
            "DATE_ADD" | "DATE_SUB" => ("DATE", false, true),
            "DATETIME_ADD" | "DATETIME_SUB" => ("TIMESTAMP", true, true),
            "TIMESTAMP_ADD" | "TIMESTAMP_SUB" => ("TIMESTAMPTZ", true, false),
            _ => return no(format!("the function {name}")),
        };
        let interval_sql = match part.as_str() {
            "MICROSECOND" if allow_time_parts => {
                format!("to_microseconds(CAST({amount} AS BIGINT))")
            }
            "MILLISECOND" if allow_time_parts => {
                format!("to_milliseconds(CAST({amount} AS BIGINT))")
            }
            "SECOND" if allow_time_parts => format!("to_seconds(CAST({amount} AS BIGINT))"),
            "MINUTE" if allow_time_parts => format!("to_minutes(CAST({amount} AS BIGINT))"),
            "HOUR" if allow_time_parts => format!("to_hours(CAST({amount} AS BIGINT))"),
            "DAY" => format!("to_days(CAST({amount} AS INTEGER))"),
            "WEEK" if allow_month_year => format!("to_days(CAST(({amount} * 7) AS INTEGER))"),
            "MONTH" if allow_month_year => format!("to_months(CAST({amount} AS INTEGER))"),
            "QUARTER" if allow_month_year => format!("to_months(CAST(({amount} * 3) AS INTEGER))"),
            "YEAR" if allow_month_year => format!("to_years(CAST({amount} AS INTEGER))"),
            _ => return no(format!("{name} by {part}")),
        };
        let op = if name.ends_with("_ADD") { "+" } else { "-" };
        // DuckDB returns TIMESTAMP for DATE +/- INTERVAL; cast back to match BigQuery's return type.
        Ok(format!(
            "CAST((CAST({value} AS {target_type}) {op} {interval_sql}) AS {target_type})"
        ))
    }

    fn window_spec(&self, spec: &WindowSpec) -> Out {
        if spec.base.is_some() {
            return no("a window that extends a named window");
        }
        let mut parts = Vec::new();
        if !spec.partition_by.is_empty() {
            let by: Result<Vec<String>, _> =
                spec.partition_by.iter().map(|e| self.expr(e)).collect();
            parts.push(format!("PARTITION BY {}", by?.join(", ")));
        }
        if !spec.order_by.is_empty() {
            parts.push(format!(
                "ORDER BY {}",
                self.order_by(&spec.order_by, false)?
            ));
        }
        if let Some(frame) = &spec.frame {
            let units = match frame.units {
                FrameUnits::Rows => "ROWS",
                FrameUnits::Range => "RANGE",
            };
            match &frame.end {
                Some(end) => parts.push(format!(
                    "{units} BETWEEN {} AND {}",
                    self.frame_bound(&frame.start)?,
                    self.frame_bound(end)?
                )),
                None => parts.push(format!("{units} {}", self.frame_bound(&frame.start)?)),
            }
        }
        Ok(parts.join(" "))
    }

    fn frame_bound(&self, bound: &FrameBound) -> Out {
        Ok(match bound {
            FrameBound::UnboundedPreceding => "UNBOUNDED PRECEDING".into(),
            FrameBound::UnboundedFollowing => "UNBOUNDED FOLLOWING".into(),
            FrameBound::CurrentRow => "CURRENT ROW".into(),
            FrameBound::Preceding(e) => format!("{} PRECEDING", self.expr(e)?),
            FrameBound::Following(e) => format!("{} FOLLOWING", self.expr(e)?),
        })
    }
}

/// The scalar functions only generated queries use.
fn generated_scalar(name: &str, args: &[String]) -> Result<Option<String>, Unsupported> {
    Ok(Some(match name {
        // BigQuery writes a NULL as the JSON text null; DuckDB's to_json gives SQL NULL
        "TO_JSON_STRING" => {
            check_arity(name, args, 1, 1)?;
            format!("COALESCE(CAST(to_json({}) AS VARCHAR), 'null')", args[0])
        }
        "IS_NAN" => {
            check_arity(name, args, 1, 1)?;
            format!("isnan(CAST({} AS DOUBLE))", args[0])
        }
        "IS_INF" => {
            check_arity(name, args, 1, 1)?;
            format!("isinf(CAST({} AS DOUBLE))", args[0])
        }
        // a NULL argument makes the result NULL in BigQuery; DuckDB's greatest/least skip it
        "GREATEST" | "LEAST" => {
            check_arity(name, args, 2, usize::MAX)?;
            let any_null: Vec<String> = args.iter().map(|a| format!("{a} IS NULL")).collect();
            format!(
                "CASE WHEN {} THEN NULL ELSE {}({}) END",
                any_null.join(" OR "),
                name.to_ascii_lowercase(),
                args.join(", ")
            )
        }
        _ => return Ok(None),
    }))
}

fn all_digits(text: &str) -> bool {
    !text.is_empty() && text.chars().all(|c| c.is_ascii_digit())
}

/// `1.5`, `.5`, `1.`, `1e10`, `2.5E-3`: what the lexer calls a float, so it can sit in a string.
fn is_float_text(text: &str) -> bool {
    let (mantissa, exponent) = match text.split_once(['e', 'E']) {
        Some((m, e)) => (m, Some(e)),
        None => (text, None),
    };
    let digits = mantissa.chars().filter(|c| c.is_ascii_digit()).count();
    let mantissa_ok = digits > 0
        && mantissa.chars().all(|c| c.is_ascii_digit() || c == '.')
        && mantissa.matches('.').count() <= 1;
    let exponent_ok = exponent.is_none_or(|e| {
        let digits = e.strip_prefix(['+', '-']).unwrap_or(e);
        all_digits(digits)
    });
    mantissa_ok && exponent_ok
}

/// The divisor of `/` or `MOD`: a nonzero numeric literal is itself; anything else raises
/// BigQuery's error for a zero (DuckDB would return infinity or `NULL`).
fn nonzero(text: &str, expr: &Expr) -> String {
    let literal = match expr.unnested() {
        Expr::Literal(Literal::Int(n)) => n.chars().any(|c| c != '0'),
        Expr::Literal(Literal::Float(f)) => f.chars().any(|c| c.is_ascii_digit() && c != '0'),
        _ => false,
    };
    if literal {
        text.to_string()
    } else {
        format!("CASE WHEN {text} = 0 THEN error('division by zero') ELSE {text} END")
    }
}

fn check_arity(name: &str, args: &[String], min: usize, max: usize) -> Result<(), Unsupported> {
    if args.len() < min || args.len() > max {
        return no(format!("{name} with {} arguments", args.len()));
    }
    Ok(())
}

/// Aggregates whose BigQuery and DuckDB results agree (`COUNT(*)` and `COUNTIF` are handled apart).
fn aggregate(name: &str) -> Option<&'static str> {
    Some(match name {
        "COUNT" => "count",
        "SUM" => "sum",
        "AVG" => "avg",
        "MIN" => "min",
        "MAX" => "max",
        "ANY_VALUE" => "any_value",
        "STRING_AGG" => "string_agg",
        "LOGICAL_AND" => "bool_and",
        "LOGICAL_OR" => "bool_or",
        "STDDEV" | "STDDEV_SAMP" => "stddev_samp",
        "STDDEV_POP" => "stddev_pop",
        "VARIANCE" | "VAR_SAMP" => "var_samp",
        "VAR_POP" => "var_pop",
        _ => return None,
    })
}

/// Window-only functions: the DuckDB name and the number of arguments allowed.
fn window(name: &str) -> Option<(&'static str, usize, usize)> {
    Some(match name {
        "ROW_NUMBER" => ("row_number", 0, 0),
        "RANK" => ("rank", 0, 0),
        "DENSE_RANK" => ("dense_rank", 0, 0),
        "PERCENT_RANK" => ("percent_rank", 0, 0),
        "CUME_DIST" => ("cume_dist", 0, 0),
        "NTILE" => ("ntile", 1, 1),
        "LAG" => ("lag", 1, 3),
        "LEAD" => ("lead", 1, 3),
        "FIRST_VALUE" => ("first_value", 1, 1),
        "LAST_VALUE" => ("last_value", 1, 1),
        "NTH_VALUE" => ("nth_value", 2, 2),
        _ => return None,
    })
}

/// Scalar functions that are the same call in DuckDB: the DuckDB name and the arguments allowed.
fn scalar(name: &str) -> Option<(&'static str, usize, usize)> {
    Some(match name {
        "ABS" => ("abs", 1, 1),
        "SIGN" => ("sign", 1, 1),
        "CEIL" | "CEILING" => ("ceil", 1, 1),
        "FLOOR" => ("floor", 1, 1),
        "ROUND" => ("round", 1, 2),
        "SQRT" => ("sqrt", 1, 1),
        "COALESCE" => ("coalesce", 1, usize::MAX),
        "NULLIF" => ("nullif", 2, 2),
        "LENGTH" | "CHAR_LENGTH" | "CHARACTER_LENGTH" => ("length", 1, 1),
        "UPPER" => ("upper", 1, 1),
        "LOWER" => ("lower", 1, 1),
        "TRIM" => ("trim", 1, 2),
        "LTRIM" => ("ltrim", 1, 2),
        "RTRIM" => ("rtrim", 1, 2),
        "REPLACE" => ("replace", 3, 3),
        "STARTS_WITH" => ("starts_with", 2, 2),
        "ENDS_WITH" => ("ends_with", 2, 2),
        "STRPOS" => ("strpos", 2, 2),
        "REVERSE" => ("reverse", 1, 1),
        "REGEXP_CONTAINS" => ("regexp_matches", 2, 2),
        "ARRAY_LENGTH" => ("len", 1, 1),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn go(sql: &str) -> Result<String, String> {
        let statement = kumosql_sql::parse_statement(sql).expect("parses");
        translate(&statement)
    }

    fn generated(sql: &str) -> Result<String, String> {
        let statement = kumosql_sql::parse_statement(sql).expect("parses");
        translate_generated(&statement)
    }

    #[test]
    fn a_plain_select_is_quoted_and_on_one_line() {
        assert_eq!(
            go("SELECT id, name AS who FROM `shop.orders` AS o WHERE amount > 3 ORDER BY id DESC LIMIT 5").unwrap(),
            "SELECT \"id\", \"name\" AS \"who\" FROM \"shop\".\"orders\" AS \"o\" WHERE (\"amount\" > 3) ORDER BY \"id\" DESC LIMIT 5"
        );
    }

    #[test]
    fn literals_keep_their_bigquery_types() {
        assert_eq!(go("SELECT 1.5").unwrap(), "SELECT CAST('1.5' AS DOUBLE)");
        assert_eq!(
            go("SELECT 1e3, .5").unwrap(),
            "SELECT CAST('1e3' AS DOUBLE), CAST('.5' AS DOUBLE)"
        );
        assert_eq!(
            go("SELECT NUMERIC '1.5'").unwrap(),
            "SELECT CAST('1.5' AS DECIMAL(38, 9))"
        );
        assert_eq!(
            go("SELECT TIMESTAMP '2024-01-01 00:00:00'").unwrap(),
            "SELECT CAST('2024-01-01 00:00:00' AS TIMESTAMPTZ)"
        );
        assert_eq!(
            go("SELECT DATETIME '2024-01-01 00:00:00'").unwrap(),
            "SELECT CAST('2024-01-01 00:00:00' AS TIMESTAMP)"
        );
        assert_eq!(go("SELECT b'AB'").unwrap(), "SELECT from_hex('4142')");
    }

    #[test]
    fn strings_never_carry_a_raw_line_break_or_a_quote() {
        assert_eq!(go("SELECT 'it\\'s'").unwrap(), "SELECT 'it''s'");
        assert_eq!(go(r"SELECT 'a\nb'").unwrap(), "SELECT E'a\\nb'");
        assert_eq!(go("SELECT 'a\\\\b'").unwrap(), "SELECT E'a\\\\b'");
        assert_eq!(go("SELECT \"it's\"").unwrap(), "SELECT 'it''s'");
        let multi = go("SELECT '''a\n.shell calc\nb'''").unwrap();
        assert!(!multi.contains('\n'), "{multi}");
        assert_eq!(
            string_literal("a\u{1}b").unwrap_err(),
            "a string with control characters other than tab and line breaks"
        );
        assert!(string_literal("a\0b").is_err());
        assert_eq!(quote_ident("we\"ird").unwrap(), "\"we\"\"ird\"");
        assert!(quote_ident("a\nb").is_err());
    }

    #[test]
    fn division_and_modulo_by_zero_raise_instead_of_returning_infinity_or_null() {
        assert_eq!(
            go("SELECT a / 2 FROM t").unwrap(),
            "SELECT (\"a\" / 2) FROM \"t\""
        );
        assert_eq!(
            go("SELECT a / b FROM t").unwrap(),
            "SELECT (\"a\" / CASE WHEN \"b\" = 0 THEN error('division by zero') ELSE \"b\" END) FROM \"t\""
        );
        assert!(go("SELECT 1 / 0")
            .unwrap()
            .contains("error('division by zero')"));
        assert!(go("SELECT MOD(a, b) FROM t")
            .unwrap()
            .contains("error('division by zero')"));
        assert_eq!(
            go("SELECT SAFE_DIVIDE(a, b) FROM t").unwrap(),
            "SELECT (\"a\" / NULLIF(\"b\", 0)) FROM \"t\""
        );
    }

    #[test]
    fn sql_where_the_engines_differ_is_closed_in_the_text() {
        assert_eq!(
            go("SELECT a LIKE 'x%' FROM t").unwrap(),
            "SELECT (\"a\" LIKE 'x%' ESCAPE '\\') FROM \"t\""
        );
        assert_eq!(
            go("SELECT CONCAT(a, b, 'c') FROM t").unwrap(),
            "SELECT (\"a\" || \"b\" || 'c') FROM \"t\""
        );
        assert_eq!(
            go("SELECT SUBSTR(a, 0, 2) FROM t").unwrap(),
            "SELECT substring(\"a\", CASE WHEN 0 = 0 THEN 1 ELSE 0 END, 2) FROM \"t\""
        );
        assert_eq!(
            go("SELECT COUNTIF(a > 1) FROM t").unwrap(),
            "SELECT count(*) FILTER (WHERE (\"a\" > 1)) FROM \"t\""
        );
        assert_eq!(
            go("SELECT STRING_AGG(a) FROM t").unwrap(),
            "SELECT string_agg(\"a\", ',') FROM \"t\""
        );
        assert_eq!(
            go("SELECT EXTRACT(DAYOFWEEK FROM d) FROM t").unwrap(),
            "SELECT (extract(dow FROM \"d\") + 1) FROM \"t\""
        );
        assert_eq!(
            go("SELECT a ^ b, a != b FROM t").unwrap(),
            "SELECT xor(\"a\", \"b\"), (\"a\" <> \"b\") FROM \"t\""
        );
        assert_eq!(
            go("SELECT IF(a > 1, 'x', 'y') FROM t").unwrap(),
            "SELECT CASE WHEN (\"a\" > 1) THEN 'x' ELSE 'y' END FROM \"t\""
        );
    }

    #[test]
    fn clauses_and_set_operations_are_translated() {
        assert_eq!(
            go("WITH x AS (SELECT 1 AS n) SELECT * EXCEPT (n) REPLACE (n + 1 AS m) FROM x").unwrap(),
            "WITH \"x\" AS (SELECT 1 AS \"n\") SELECT * EXCLUDE (\"n\") REPLACE ((\"n\" + 1) AS \"m\") FROM \"x\""
        );
        assert_eq!(
            go("SELECT a FROM t UNION ALL SELECT a FROM u ORDER BY 1 LIMIT 3 OFFSET 1").unwrap(),
            "SELECT \"a\" FROM \"t\" UNION ALL SELECT \"a\" FROM \"u\" ORDER BY 1 LIMIT 3 OFFSET 1"
        );
        assert_eq!(
            go("SELECT a, COUNT(*) FROM t GROUP BY 1 HAVING COUNT(*) > 1 QUALIFY ROW_NUMBER() OVER (PARTITION BY a ORDER BY a) = 1").unwrap(),
            "SELECT \"a\", count(*) FROM \"t\" GROUP BY 1 HAVING (count(*) > 1) QUALIFY (row_number() OVER (PARTITION BY \"a\" ORDER BY \"a\") = 1)"
        );
        assert_eq!(
            go("SELECT * FROM a JOIN b USING (id) LEFT JOIN c ON a.id = c.id CROSS JOIN d").unwrap(),
            "SELECT * FROM \"a\" INNER JOIN \"b\" USING (\"id\") LEFT JOIN \"c\" ON (\"a\".\"id\" = \"c\".\"id\") CROSS JOIN \"d\""
        );
        assert_eq!(
            go("SELECT SUM(a) OVER (ORDER BY a ROWS BETWEEN 1 PRECEDING AND CURRENT ROW) FROM t").unwrap(),
            "SELECT sum(\"a\") OVER (ORDER BY \"a\" ROWS BETWEEN 1 PRECEDING AND CURRENT ROW) FROM \"t\""
        );
        assert_eq!(
            go("SELECT SAFE_CAST(a AS INT64), CAST(b AS NUMERIC), CAST(c AS STRING) FROM t").unwrap(),
            "SELECT TRY_CAST(TRY_CAST(\"a\" AS DECIMAL(38, 0)) AS BIGINT), CAST(\"b\" AS DECIMAL(38, 9)), CAST(\"c\" AS VARCHAR) FROM \"t\""
        );
    }

    #[test]
    fn what_has_no_sound_translation_is_refused_by_name() {
        for (sql, what) in [
            ("SELECT GREATEST(a, b) FROM t", "the function GREATEST"),
            ("SELECT LOG(a) FROM t", "the function LOG"),
            ("SELECT ARRAY_AGG(a) FROM t", "the function ARRAY_AGG"),
            (
                "SELECT SAFE.DIVIDE(a, b) FROM t",
                "the function SAFE.DIVIDE",
            ),
            ("SELECT * FROM t, UNNEST(a)", "UNNEST without an alias"),
            ("SELECT * FROM t, UNNEST(a) AS e WITH OFFSET", "WITH OFFSET"),
            (
                "SELECT a['k'] FROM t",
                "array subscript with a non-integer index",
            ),
            ("SELECT STRUCT(a AS x) FROM t", "STRUCT values"),
            ("SELECT AS STRUCT a FROM t", "SELECT AS STRUCT"),
            (
                "SELECT a FROM t FOR SYSTEM_TIME AS OF TIMESTAMP '2024-01-01'",
                "FOR SYSTEM_TIME",
            ),
            ("SELECT @x", "query parameters"),
            ("SELECT INTERVAL 1 DAY", "INTERVAL"),
            (
                "SELECT a FROM t UNION SELECT a FROM u",
                "a set operation without ALL or DISTINCT",
            ),
            (
                "SELECT CAST(a AS STRING FORMAT 'x') FROM t",
                "CAST ... FORMAT",
            ),
            ("SELECT a FROM t GROUP BY ROLLUP(a)", "GROUP BY ROLLUP"),
            ("SELECT EXTRACT(WEEK FROM d) FROM t", "EXTRACT(WEEK"),
            (
                "SELECT a FROM t LIMIT b",
                "LIMIT with anything but an integer literal",
            ),
            ("SELECT ROW_NUMBER() FROM t", "ROW_NUMBER without OVER"),
            ("SELECT 0x1F", "hexadecimal"),
            ("SELECT BIGNUMERIC '1'", "BIGNUMERIC"),
            ("SELECT a FROM t PIVOT (SUM(b) FOR c IN ('x'))", "PIVOT"),
        ] {
            let error = go(sql).expect_err(sql);
            assert!(error.contains(what), "{sql}: {error}");
        }
    }

    #[test]
    fn date_datetime_timestamp_and_regexp_replace_translate_soundly() {
        assert_eq!(go("SELECT CURRENT_DATE").unwrap(), "SELECT current_date");
        assert_eq!(go("SELECT CURRENT_DATE()").unwrap(), "SELECT current_date");
        assert_eq!(
            go("SELECT CURRENT_DATE('UTC')").unwrap(),
            "SELECT CAST((current_timestamp AT TIME ZONE 'UTC') AS DATE)"
        );
        assert_eq!(
            go("SELECT CURRENT_DATE('America/New_York')").unwrap(),
            "SELECT CAST((current_timestamp AT TIME ZONE 'America/New_York') AS DATE)"
        );
        assert_eq!(
            go("SELECT CURRENT_DATETIME").unwrap(),
            "SELECT CAST(current_timestamp AS TIMESTAMP)"
        );
        assert_eq!(
            go("SELECT CURRENT_DATETIME()").unwrap(),
            "SELECT CAST(current_timestamp AS TIMESTAMP)"
        );
        assert_eq!(
            go("SELECT CURRENT_DATETIME('America/New_York')").unwrap(),
            "SELECT CAST((current_timestamp AT TIME ZONE 'America/New_York') AS TIMESTAMP)"
        );
        assert_eq!(
            go("SELECT CURRENT_TIMESTAMP()").unwrap(),
            "SELECT current_timestamp"
        );
        assert_eq!(
            go("SELECT DATE(2026, 1, 15)").unwrap(),
            "SELECT make_date(2026, 1, 15)"
        );
        assert_eq!(
            go("SELECT DATE(ts) FROM t").unwrap(),
            "SELECT CAST(\"ts\" AS DATE) FROM \"t\""
        );
        assert_eq!(
            go("SELECT DATETIME(d) FROM t").unwrap(),
            "SELECT CAST(\"d\" AS TIMESTAMP) FROM \"t\""
        );
        assert_eq!(
            go("SELECT DATETIME(2026, 1, 15, 8, 30, 0)").unwrap(),
            "SELECT make_timestamp(2026, 1, 15, 8, 30, CAST(0 AS DOUBLE))"
        );
        assert_eq!(
            go("SELECT TIMESTAMP(d) FROM t").unwrap(),
            "SELECT CAST(\"d\" AS TIMESTAMPTZ) FROM \"t\""
        );
        assert_eq!(
            go("SELECT DATE_ADD(d, INTERVAL 7 DAY) FROM t").unwrap(),
            "SELECT CAST((CAST(\"d\" AS DATE) + to_days(CAST(7 AS INTEGER))) AS DATE) FROM \"t\""
        );
        assert_eq!(
            go("SELECT DATE_SUB(d, INTERVAL 2 WEEK) FROM t").unwrap(),
            "SELECT CAST((CAST(\"d\" AS DATE) - to_days(CAST((2 * 7) AS INTEGER))) AS DATE) FROM \"t\""
        );
        assert_eq!(
            go("SELECT DATE_ADD(d, INTERVAL 1 MONTH) FROM t").unwrap(),
            "SELECT CAST((CAST(\"d\" AS DATE) + to_months(CAST(1 AS INTEGER))) AS DATE) FROM \"t\""
        );
        assert_eq!(
            go("SELECT DATE_SUB(d, INTERVAL 1 QUARTER) FROM t").unwrap(),
            "SELECT CAST((CAST(\"d\" AS DATE) - to_months(CAST((1 * 3) AS INTEGER))) AS DATE) FROM \"t\""
        );
        assert_eq!(
            go("SELECT DATE_ADD(d, INTERVAL n YEAR) FROM t").unwrap(),
            "SELECT CAST((CAST(\"d\" AS DATE) + to_years(CAST(\"n\" AS INTEGER))) AS DATE) FROM \"t\""
        );
        assert_eq!(
            go("SELECT DATETIME_ADD(dt, INTERVAL 3 HOUR) FROM t").unwrap(),
            "SELECT CAST((CAST(\"dt\" AS TIMESTAMP) + to_hours(CAST(3 AS BIGINT))) AS TIMESTAMP) FROM \"t\""
        );
        assert_eq!(
            go("SELECT DATETIME_SUB(dt, INTERVAL 15 MINUTE) FROM t").unwrap(),
            "SELECT CAST((CAST(\"dt\" AS TIMESTAMP) - to_minutes(CAST(15 AS BIGINT))) AS TIMESTAMP) FROM \"t\""
        );
        assert_eq!(
            go("SELECT DATETIME_ADD(dt, INTERVAL 30 SECOND) FROM t").unwrap(),
            "SELECT CAST((CAST(\"dt\" AS TIMESTAMP) + to_seconds(CAST(30 AS BIGINT))) AS TIMESTAMP) FROM \"t\""
        );
        assert_eq!(
            go("SELECT DATETIME_SUB(dt, INTERVAL 1 MONTH) FROM t").unwrap(),
            "SELECT CAST((CAST(\"dt\" AS TIMESTAMP) - to_months(CAST(1 AS INTEGER))) AS TIMESTAMP) FROM \"t\""
        );
        assert_eq!(
            go("SELECT TIMESTAMP_ADD(ts, INTERVAL 2 HOUR) FROM t").unwrap(),
            "SELECT CAST((CAST(\"ts\" AS TIMESTAMPTZ) + to_hours(CAST(2 AS BIGINT))) AS TIMESTAMPTZ) FROM \"t\""
        );
        assert_eq!(
            go("SELECT TIMESTAMP_SUB(ts, INTERVAL 45 SECOND) FROM t").unwrap(),
            "SELECT CAST((CAST(\"ts\" AS TIMESTAMPTZ) - to_seconds(CAST(45 AS BIGINT))) AS TIMESTAMPTZ) FROM \"t\""
        );
        assert_eq!(
            go("SELECT TIMESTAMP_ADD(ts, INTERVAL 500 MILLISECOND) FROM t").unwrap(),
            "SELECT CAST((CAST(\"ts\" AS TIMESTAMPTZ) + to_milliseconds(CAST(500 AS BIGINT))) AS TIMESTAMPTZ) FROM \"t\""
        );
        assert_eq!(
            go("SELECT TIMESTAMP_SUB(ts, INTERVAL 100 MICROSECOND) FROM t").unwrap(),
            "SELECT CAST((CAST(\"ts\" AS TIMESTAMPTZ) - to_microseconds(CAST(100 AS BIGINT))) AS TIMESTAMPTZ) FROM \"t\""
        );
        assert_eq!(
            go("SELECT TIMESTAMP_ADD(ts, INTERVAL 1 DAY) FROM t").unwrap(),
            "SELECT CAST((CAST(\"ts\" AS TIMESTAMPTZ) + to_days(CAST(1 AS INTEGER))) AS TIMESTAMPTZ) FROM \"t\""
        );
        assert_eq!(
            go("SELECT DATETIME_DIFF(a, b, HOUR) FROM t").unwrap(),
            "SELECT date_diff('hour', CAST(\"b\" AS TIMESTAMP), CAST(\"a\" AS TIMESTAMP)) FROM \"t\""
        );
        assert_eq!(
            go("SELECT DATETIME_DIFF(a, b, MINUTE) FROM t").unwrap(),
            "SELECT date_diff('minute', CAST(\"b\" AS TIMESTAMP), CAST(\"a\" AS TIMESTAMP)) FROM \"t\""
        );
        assert_eq!(
            go("SELECT DATETIME_DIFF(a, b, SECOND) FROM t").unwrap(),
            "SELECT date_diff('second', CAST(\"b\" AS TIMESTAMP), CAST(\"a\" AS TIMESTAMP)) FROM \"t\""
        );
        assert_eq!(
            go("SELECT DATETIME_DIFF(a, b, DAY) FROM t").unwrap(),
            "SELECT date_diff('day', CAST(\"b\" AS TIMESTAMP), CAST(\"a\" AS TIMESTAMP)) FROM \"t\""
        );
        assert_eq!(
            go("SELECT DATETIME_DIFF(a, b, YEAR) FROM t").unwrap(),
            "SELECT date_diff('year', CAST(\"b\" AS TIMESTAMP), CAST(\"a\" AS TIMESTAMP)) FROM \"t\""
        );
        assert_eq!(
            go("SELECT LEFT(s, 3), LEFT(s, 0), LEFT(s, n) FROM t").unwrap(),
            "SELECT left(\"s\", 3), left(\"s\", 0), left(\"s\", CASE WHEN \"n\" < 0 THEN error('LEFT length cannot be negative') ELSE \"n\" END) FROM \"t\""
        );
        assert_eq!(
            go("SELECT LEFT(s, -1) FROM t").unwrap(),
            "SELECT left(\"s\", CASE WHEN (-1) < 0 THEN error('LEFT length cannot be negative') ELSE (-1) END) FROM \"t\""
        );
        assert_eq!(
            go("SELECT REGEXP_REPLACE(s, 'a+', 'b') FROM t").unwrap(),
            "SELECT regexp_replace(\"s\", 'a+', 'b', 'g') FROM \"t\""
        );

        for (sql, what) in [
            ("SELECT CURRENT_DATE(tz) FROM t", "non-literal time zone"),
            (
                "SELECT CURRENT_DATETIME(tz) FROM t",
                "non-literal time zone",
            ),
            ("SELECT CURRENT_DATE('')", "invalid time zone"),
            ("SELECT CURRENT_DATETIME('UTC', 'extra')", "2 arguments"),
            ("SELECT CURRENT_DATE('UTC') OVER ()", "in this form"),
            ("SELECT DATE(ts, 'UTC') FROM t", "time zone"),
            ("SELECT DATETIME(d, t) FROM tbl", "2 arguments"),
            ("SELECT TIMESTAMP(d, 'UTC') FROM t", "time zone"),
            (
                "SELECT DATE_ADD(d, INTERVAL 1 HOUR) FROM t",
                "DATE_ADD by HOUR",
            ),
            (
                "SELECT DATE_SUB(d, INTERVAL 1 SECOND) FROM t",
                "DATE_SUB by SECOND",
            ),
            (
                "SELECT TIMESTAMP_ADD(ts, INTERVAL 1 MONTH) FROM t",
                "TIMESTAMP_ADD by MONTH",
            ),
            (
                "SELECT TIMESTAMP_SUB(ts, INTERVAL 1 WEEK) FROM t",
                "TIMESTAMP_SUB by WEEK",
            ),
            ("SELECT DATE_ADD(d, n) FROM t", "INTERVAL argument"),
            (
                "SELECT DATETIME_DIFF(a, b, WEEK) FROM t",
                "DATETIME_DIFF by WEEK",
            ),
            (
                "SELECT DATETIME_DIFF(a, b, ISOWEEK) FROM t",
                "DATETIME_DIFF by ISOWEEK",
            ),
            ("SELECT LEFT(s, 1, 2) FROM t", "LEFT with 3 arguments"),
            (
                "SELECT REGEXP_REPLACE(s, 'a') FROM t",
                "REGEXP_REPLACE with 2 arguments",
            ),
        ] {
            let error = go(sql).expect_err(sql);
            assert!(error.contains(what), "{sql}: {error}");
        }
    }

    #[test]
    fn array_subscripts_and_unnest_translate_soundly() {
        assert_eq!(
            go("SELECT items[SAFE_OFFSET(0)] FROM orders").unwrap(),
            "SELECT CASE WHEN 0 < 0 THEN NULL ELSE list_extract(\"items\", 0 + 1) END FROM \"orders\""
        );
        assert_eq!(
            go("SELECT items[SAFE_ORDINAL(1)] FROM orders").unwrap(),
            "SELECT CASE WHEN 1 < 1 THEN NULL ELSE list_extract(\"items\", 1) END FROM \"orders\""
        );
        assert_eq!(
            go("SELECT items[OFFSET(i)] FROM orders").unwrap(),
            "SELECT CASE WHEN \"items\" IS NULL OR \"i\" IS NULL THEN NULL WHEN \"i\" < 0 OR \"i\" >= len(\"items\") THEN error('array subscript out of bounds') ELSE list_extract(\"items\", \"i\" + 1) END FROM \"orders\""
        );
        assert_eq!(
            go("SELECT items[ORDINAL(1)] FROM orders").unwrap(),
            "SELECT CASE WHEN \"items\" IS NULL OR 1 IS NULL THEN NULL WHEN 1 < 1 OR 1 > len(\"items\") THEN error('array subscript out of bounds') ELSE list_extract(\"items\", 1) END FROM \"orders\""
        );
        assert_eq!(
            go("SELECT items[0] FROM orders").unwrap(),
            "SELECT CASE WHEN \"items\" IS NULL OR 0 IS NULL THEN NULL WHEN 0 < 0 OR 0 >= len(\"items\") THEN error('array subscript out of bounds') ELSE list_extract(\"items\", 0 + 1) END FROM \"orders\""
        );
        assert_eq!(
            generated("SELECT ARRAY_AGG(x IGNORE NULLS)[SAFE_OFFSET(1)] FROM t").unwrap(),
            "SELECT CASE WHEN 1 < 0 THEN NULL ELSE list_extract(list(\"x\") FILTER (WHERE (\"x\" IS NOT NULL)), 1 + 1) END FROM \"t\""
        );
        assert_eq!(
            go("SELECT elem FROM orders, UNNEST(orders.items) AS elem").unwrap(),
            "SELECT \"elem\" FROM \"orders\", UNNEST(\"orders\".\"items\") AS \"kumo_unnest_elem\"(\"elem\")"
        );
        assert_eq!(
            go("SELECT elem FROM orders CROSS JOIN UNNEST(orders.items) AS elem").unwrap(),
            "SELECT \"elem\" FROM \"orders\" CROSS JOIN UNNEST(\"orders\".\"items\") AS \"kumo_unnest_elem\"(\"elem\")"
        );
        assert_eq!(
            go("SELECT elem FROM orders LEFT JOIN UNNEST(orders.items) AS elem").unwrap(),
            "SELECT \"elem\" FROM \"orders\" LEFT JOIN UNNEST(\"orders\".\"items\") AS \"kumo_unnest_elem\"(\"elem\") ON TRUE"
        );
        assert_eq!(
            go("SELECT elem FROM orders LEFT JOIN UNNEST(orders.items) AS elem ON elem = orders.id")
                .unwrap(),
            "SELECT \"elem\" FROM \"orders\" LEFT JOIN UNNEST(\"orders\".\"items\") AS \"kumo_unnest_elem\"(\"elem\") ON (\"elem\" = \"orders\".\"id\")"
        );
        for (sql, what) in [
            (
                "SELECT * FROM orders, UNNEST(orders.items) AS elem WITH OFFSET AS pos",
                "WITH OFFSET",
            ),
            (
                "SELECT * FROM orders, UNNEST(orders.items)",
                "without an alias",
            ),
            (
                "SELECT * FROM orders RIGHT JOIN UNNEST(orders.items) AS elem",
                "without ON or USING",
            ),
            ("SELECT payload['key'] FROM events", "non-integer index"),
        ] {
            let error = go(sql).expect_err(sql);
            assert!(error.contains(what), "{sql}: {error}");
        }
    }

    #[test]
    fn only_a_query_translates() {
        let statement = kumosql_sql::parse_statement("DELETE FROM t WHERE TRUE").unwrap();
        assert_eq!(translate(&statement).unwrap_err(), "anything but a SELECT");
        assert_eq!(
            translate_generated(&statement).unwrap_err(),
            "anything but a SELECT"
        );
    }

    /// What only generated queries may use: each is refused in a person's query by the same name
    /// it always had, and has its DuckDB form in a generated one.
    #[test]
    fn generated_queries_may_use_what_the_generators_write_and_a_persons_may_not() {
        for (sql, strict, generated_text) in [
            (
                "SELECT a FROM t TABLESAMPLE SYSTEM (10 PERCENT)",
                "TABLESAMPLE",
                "SELECT \"a\" FROM \"t\" TABLESAMPLE bernoulli (10 PERCENT)",
            ),
            (
                "SELECT TO_JSON_STRING(s) FROM t",
                "the function TO_JSON_STRING",
                "SELECT COALESCE(CAST(to_json(\"s\") AS VARCHAR), 'null') FROM \"t\"",
            ),
            (
                "SELECT STRUCT(a AS x, b AS y) FROM t",
                "STRUCT values",
                "SELECT struct_pack(\"x\" := \"a\", \"y\" := \"b\") FROM \"t\"",
            ),
            (
                "SELECT ARRAY_AGG(x IGNORE NULLS ORDER BY k DESC LIMIT 3) FROM t",
                "ARRAY_AGG ... LIMIT",
                "SELECT list_slice(list(\"x\" ORDER BY \"k\" DESC) FILTER (WHERE (\"x\" IS NOT NULL)), 1, 3) FROM \"t\"",
            ),
            (
                "SELECT GREATEST(a, 2) FROM t",
                "the function GREATEST",
                "SELECT CASE WHEN \"a\" IS NULL OR 2 IS NULL THEN NULL ELSE greatest(\"a\", 2) END FROM \"t\"",
            ),
            (
                "SELECT IS_NAN(a), IS_INF(a) FROM t",
                "the function IS_NAN",
                "SELECT isnan(CAST(\"a\" AS DOUBLE)), isinf(CAST(\"a\" AS DOUBLE)) FROM \"t\"",
            ),
        ] {
            let error = go(sql).expect_err(sql);
            assert!(error.contains(strict), "{sql}: {error}");
            assert_eq!(generated(sql).unwrap(), generated_text, "{sql}");
        }
    }

    #[test]
    fn generated_queries_still_refuse_what_has_no_sound_translation() {
        for (sql, what) in [
            // BigQuery raises for a NULL element; DuckDB would not
            ("SELECT ARRAY_AGG(x) FROM t", "ARRAY_AGG in this form"),
            (
                "SELECT ARRAY_AGG(DISTINCT x IGNORE NULLS) FROM t",
                "ARRAY_AGG in this form",
            ),
            ("SELECT STRUCT(a, b) FROM t", "unnamed field"),
            (
                "SELECT STRUCT(a AS x, b AS X) FROM t",
                "repeated field name",
            ),
            ("SELECT * FROM t, UNNEST(a) AS e WITH OFFSET", "WITH OFFSET"),
            ("SELECT * FROM t, UNNEST(a)", "without an alias"),
            (
                "SELECT a FROM t TABLESAMPLE SYSTEM (10 ROWS)",
                "this TABLESAMPLE",
            ),
            (
                "SELECT a FROM t TABLESAMPLE RESERVOIR (10 PERCENT)",
                "this TABLESAMPLE",
            ),
            ("SELECT LOG(a) FROM t", "the function LOG"),
            ("SELECT a FROM READ_CSV('x.csv')", "the table function"),
            (
                "SELECT TO_JSON_STRING(a, TRUE) FROM t",
                "TO_JSON_STRING with 2 arguments",
            ),
            ("SELECT GREATEST(a) FROM t", "GREATEST with 1 arguments"),
        ] {
            let error = generated(sql).expect_err(sql);
            assert!(error.contains(what), "{sql}: {error}");
        }
    }

    #[test]
    fn a_generated_query_is_still_one_line_of_quoted_names() {
        let text = generated(
            "WITH l AS (SELECT a AS `odd \"name`, 1 AS m FROM `p.d.t` AS s) SELECT COUNTIF(m = 1) AS n FROM l",
        )
        .unwrap();
        assert!(!text.contains('\n'));
        assert_eq!(
            text,
            "WITH \"l\" AS (SELECT \"a\" AS \"odd \"\"name\", 1 AS \"m\" FROM \"p\".\"d\".\"t\" AS \"s\") SELECT count(*) FILTER (WHERE (\"m\" = 1)) AS \"n\" FROM \"l\""
        );
    }
}
