//! Reads one GoogleSQL `CREATE [OR REPLACE] TABLE|VIEW ... AS <query>` statement
//! into the parts an SQLX model needs: the target, the model kind, the query
//! text and the extra config fields.
//!
//! The parser is deliberately narrow. Whenever a clause cannot be carried over
//! to SQLX exactly (column lists, `IF NOT EXISTS`, temporary or materialized
//! objects, `COPY`/`CLONE`/`LIKE`, comments inside config values, unknown
//! clauses, more than one statement), it returns `None` so the caller can keep
//! the statement as an operation instead.

use std::collections::HashSet;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Model {
    /// Unquoted `database`/`schema`/`name` parts, one to three of them.
    pub target: Vec<String>,
    /// `"table"` or `"view"`.
    pub kind: &'static str,
    /// The query after `AS`, verbatim, without a trailing semicolon.
    pub query: String,
    /// Extra SQLX config fields without trailing commas, such as
    /// `description: "..."` or `bigquery: { partitionBy: "..." }`.
    pub config: Vec<String>,
    /// Whether the statement said `OR REPLACE`.
    pub replace: bool,
    /// The comments that precede the statement, verbatim, or empty.
    pub header: String,
}

pub(super) fn model(sql: &str) -> Option<Model> {
    let lexed = lex(sql)?;
    let mut toks = lexed.toks.as_slice();
    if toks.last().is_some_and(|t| t.kind == Kind::Punct(';')) {
        toks = &toks[..toks.len() - 1];
    }
    if toks.iter().any(|t| t.kind == Kind::Punct(';')) {
        return None;
    }
    let mut p = Parser {
        sql,
        toks,
        comments: &lexed.comments,
        i: 0,
    };

    if !p.eat_kw("CREATE") {
        return None;
    }
    let replace = if p.eat_kw("OR") {
        if !p.eat_kw("REPLACE") {
            return None;
        }
        true
    } else {
        false
    };
    let kind = if p.eat_kw("TABLE") {
        "table"
    } else if p.eat_kw("VIEW") {
        "view"
    } else {
        return None;
    };
    let target = p.path()?;

    let mut config = Vec::new();
    let mut bigquery = Vec::new();
    let mut stage = 0;
    loop {
        let t = p.peek()?;
        if p.eat_kw("AS") {
            break;
        }
        let next = if kind == "table" && p.is_kw(t, "PARTITION") {
            1
        } else if kind == "table" && p.is_kw(t, "CLUSTER") {
            2
        } else if p.is_kw(t, "OPTIONS") {
            3
        } else {
            return None;
        };
        if next <= stage {
            return None;
        }
        stage = next;
        p.i += 1;
        match next {
            1 => {
                if !p.eat_kw("BY") {
                    return None;
                }
                let expr = p.partition_expr()?;
                bigquery.push(format!("partitionBy: {}", js(&expr)));
            }
            2 => {
                if !p.eat_kw("BY") {
                    return None;
                }
                let cols = p.cluster_columns()?;
                let cols: Vec<String> = cols.iter().map(|c| js(c)).collect();
                bigquery.push(format!("clusterBy: [{}]", cols.join(", ")));
            }
            _ => p.options(kind, &mut config, &mut bigquery)?,
        }
    }

    let first = p.peek()?;
    let starts_query = p.is_kw(first, "SELECT")
        || p.is_kw(first, "WITH")
        || p.is_kw(first, "FROM")
        || first.kind == Kind::Punct('(');
    if !starts_query {
        return None;
    }
    let last = toks.last()?;
    let query = sql[first.start..last.end].to_string();

    if !bigquery.is_empty() {
        config.push(format!("bigquery: {{ {} }}", bigquery.join(", ")));
    }
    Some(Model {
        target,
        kind,
        query,
        config,
        replace,
        header: String::new(),
    })
}

/// A JavaScript string literal for `s` (JSON string syntax is valid JavaScript).
fn js(s: &str) -> String {
    serde_json::Value::String(s.to_string()).to_string()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Word,
    Quoted,
    Str,
    Punct(char),
}

#[derive(Debug, Clone, Copy)]
struct Tok {
    kind: Kind,
    start: usize,
    end: usize,
}

struct Lexed {
    toks: Vec<Tok>,
    comments: Vec<(usize, usize)>,
}

fn lex(sql: &str) -> Option<Lexed> {
    use kumosql_sql::TokenKind;
    let mut toks = Vec::new();
    let mut comments = Vec::new();
    for token in kumosql_sql::tokenize_with_trivia(sql).ok()? {
        let start = token.span.start;
        let end = token.span.end;
        let kind = match token.kind {
            TokenKind::Whitespace => continue,
            TokenKind::Comment(_) => {
                comments.push((start, end));
                continue;
            }
            TokenKind::QuotedIdentifier(_) => Kind::Quoted,
            TokenKind::String { .. } => Kind::Str,
            TokenKind::Word | TokenKind::Integer => Kind::Word,
            _ => Kind::Punct(token.text.chars().next()?),
        };
        toks.push(Tok { kind, start, end });
    }
    Some(Lexed { toks, comments })
}

fn decode_str(text: &str) -> Option<String> {
    let token = kumosql_sql::tokenize(text).ok()?.pop()?;
    let kumosql_sql::TokenKind::String { value, raw, .. } = token.kind else {
        return None;
    };
    if !raw
        && text.as_bytes().windows(3).any(|chunk| {
            chunk[0] == b'\\'
                && (matches!(chunk[1], b'x' | b'X')
                    && matches!(chunk[2], b'8'..=b'9' | b'a'..=b'f' | b'A'..=b'F')
                    || matches!(chunk[1], b'2' | b'3'))
        })
    {
        return None;
    }
    Some(value)
}

struct Parser<'a> {
    sql: &'a str,
    toks: &'a [Tok],
    comments: &'a [(usize, usize)],
    i: usize,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Option<Tok> {
        self.toks.get(self.i).copied()
    }

    fn text(&self, t: Tok) -> &'a str {
        &self.sql[t.start..t.end]
    }

    fn is_kw(&self, t: Tok, kw: &str) -> bool {
        t.kind == Kind::Word && self.text(t).eq_ignore_ascii_case(kw)
    }

    fn eat_kw(&mut self, kw: &str) -> bool {
        match self.peek() {
            Some(t) if self.is_kw(t, kw) => {
                self.i += 1;
                true
            }
            _ => false,
        }
    }

    fn eat_punct(&mut self, c: char) -> bool {
        match self.peek() {
            Some(t) if t.kind == Kind::Punct(c) => {
                self.i += 1;
                true
            }
            _ => false,
        }
    }

    /// Source text spanning `toks[from..to]`, refused when a comment sits inside it.
    fn span(&self, from: usize, to: usize) -> Option<&'a str> {
        if from >= to {
            return None;
        }
        let (start, end) = (self.toks[from].start, self.toks[to - 1].end);
        if self.comments.iter().any(|&(c, _)| c >= start && c < end) {
            return None;
        }
        Some(&self.sql[start..end])
    }

    /// The contents of a backtick-quoted identifier, without escapes.
    fn quoted(&self, t: Tok) -> Option<&'a str> {
        let inner = &self.sql[t.start + 1..t.end - 1];
        (!inner.is_empty() && !inner.contains('\\')).then_some(inner)
    }

    /// A one-to-three part table path such as `` `p.d.t` ``, `my-proj.d.t` or `d.t`.
    fn path(&mut self) -> Option<Vec<String>> {
        let mut parts = Vec::new();
        loop {
            let t = self.peek()?;
            match t.kind {
                Kind::Quoted => {
                    self.i += 1;
                    for part in self.quoted(t)?.split('.') {
                        if part.is_empty() {
                            return None;
                        }
                        parts.push(part.to_string());
                    }
                }
                Kind::Word => {
                    // Unquoted project ids may contain hyphens: `my-project.ds.t`.
                    let start = t.start;
                    let mut end = t.end;
                    self.i += 1;
                    while let (Some(dash), Some(next)) =
                        (self.toks.get(self.i), self.toks.get(self.i + 1))
                    {
                        if dash.kind == Kind::Punct('-')
                            && dash.start == end
                            && next.kind == Kind::Word
                            && next.start == dash.end
                        {
                            end = next.end;
                            self.i += 2;
                        } else {
                            break;
                        }
                    }
                    parts.push(self.sql[start..end].to_string());
                }
                _ => return None,
            }
            if !self.eat_punct('.') {
                break;
            }
        }
        (1..=3).contains(&parts.len()).then_some(parts)
    }

    /// The expression after `PARTITION BY`, up to the next clause.
    fn partition_expr(&mut self) -> Option<String> {
        let from = self.i;
        let mut depth = 0i32;
        while let Some(t) = self.peek() {
            match t.kind {
                Kind::Punct('(' | '[' | '{') => depth += 1,
                Kind::Punct(')' | ']' | '}') => depth -= 1,
                _ if depth == 0
                    && (self.is_kw(t, "CLUSTER")
                        || self.is_kw(t, "OPTIONS")
                        || self.is_kw(t, "AS")) =>
                {
                    break
                }
                _ => {}
            }
            if depth < 0 {
                return None;
            }
            self.i += 1;
        }
        if depth != 0 {
            return None;
        }
        self.span(from, self.i).map(str::to_string)
    }

    /// The column names after `CLUSTER BY`.
    fn cluster_columns(&mut self) -> Option<Vec<String>> {
        let mut cols = Vec::new();
        loop {
            let t = self.peek()?;
            let name = match t.kind {
                Kind::Word if !self.is_kw(t, "OPTIONS") && !self.is_kw(t, "AS") => self.text(t),
                Kind::Quoted => self.quoted(t).filter(|q| !q.contains('.'))?,
                _ => return None,
            };
            self.i += 1;
            cols.push(name.to_string());
            if !self.eat_punct(',') {
                break;
            }
        }
        Some(cols)
    }

    /// `OPTIONS(name = value, ...)`, mapped onto SQLX config fields.
    fn options(
        &mut self,
        kind: &str,
        config: &mut Vec<String>,
        bigquery: &mut Vec<String>,
    ) -> Option<()> {
        if !self.eat_punct('(') {
            return None;
        }
        let mut seen = HashSet::new();
        let mut additional = Vec::new();
        if !self.eat_punct(')') {
            loop {
                let name_tok = self.peek().filter(|t| t.kind == Kind::Word)?;
                let name = self.text(name_tok).to_ascii_lowercase();
                self.i += 1;
                if !seen.insert(name.clone()) || !self.eat_punct('=') {
                    return None;
                }
                let from = self.i;
                let mut depth = 0i32;
                loop {
                    let t = self.peek()?;
                    match t.kind {
                        Kind::Punct('(' | '[' | '{') => depth += 1,
                        Kind::Punct(')' | ']' | '}') if depth == 0 => break,
                        Kind::Punct(')' | ']' | '}') => depth -= 1,
                        Kind::Punct(',') if depth == 0 => break,
                        _ => {}
                    }
                    self.i += 1;
                }
                let value = &self.toks[from..self.i];
                let raw = self.span(from, self.i)?;
                match name.as_str() {
                    "description" => {
                        let [t] = value else { return None };
                        if t.kind != Kind::Str {
                            return None;
                        }
                        config.push(format!("description: {}", js(&decode_str(self.text(*t))?)));
                    }
                    "labels" => {
                        let labels = self.labels(value)?;
                        if !labels.is_empty() {
                            bigquery.push(format!("labels: {{{}}}", labels.join(", ")));
                        }
                    }
                    "partition_expiration_days" if kind == "table" => {
                        let ok = !raw.is_empty()
                            && raw.chars().all(|c| c.is_ascii_digit() || c == '.')
                            && raw.parse::<f64>().is_ok();
                        if !ok {
                            return None;
                        }
                        bigquery.push(format!("partitionExpirationDays: {raw}"));
                    }
                    "require_partition_filter" if kind == "table" => {
                        let value = match raw.to_ascii_lowercase().as_str() {
                            "true" => "true",
                            "false" => "false",
                            _ => return None,
                        };
                        bigquery.push(format!("requirePartitionFilter: {value}"));
                    }
                    _ => additional.push(format!("{}: {}", js(&name), js(raw))),
                }
                if self.eat_punct(')') {
                    break;
                }
                if !self.eat_punct(',') {
                    return None;
                }
            }
        }
        if !additional.is_empty() {
            bigquery.push(format!("additionalOptions: {{{}}}", additional.join(", ")));
        }
        Some(())
    }

    /// `[("key", "value"), ...]` as JavaScript object entries.
    fn labels(&self, value: &[Tok]) -> Option<Vec<String>> {
        let kinds: Vec<Kind> = value.iter().map(|t| t.kind).collect();
        let inner = kinds
            .strip_prefix(&[Kind::Punct('[')])?
            .strip_suffix(&[Kind::Punct(']')])?;
        if inner.is_empty() {
            return Some(Vec::new());
        }
        let pair = [
            Kind::Punct('('),
            Kind::Str,
            Kind::Punct(','),
            Kind::Str,
            Kind::Punct(')'),
        ];
        let mut out = Vec::new();
        let mut keys = HashSet::new();
        let mut at = 1;
        loop {
            if kinds.get(at..at + 5)? != pair {
                return None;
            }
            let key = decode_str(self.text(value[at + 1]))?;
            let val = decode_str(self.text(value[at + 3]))?;
            if !keys.insert(key.clone()) {
                return None;
            }
            out.push(format!("{}: {}", js(&key), js(&val)));
            at += 5;
            match kinds.get(at)? {
                Kind::Punct(',') => at += 1,
                Kind::Punct(']') if at == kinds.len() - 1 => return Some(out),
                _ => return None,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parts(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn plain_table_with_quoted_path() {
        let m = model("CREATE OR REPLACE TABLE `proj.ds.t` AS SELECT 1 AS x;").unwrap();
        assert_eq!(m.target, parts(&["proj", "ds", "t"]));
        assert_eq!(m.kind, "table");
        assert_eq!(m.query, "SELECT 1 AS x");
        assert!(m.config.is_empty());
        assert!(m.replace);
    }

    #[test]
    fn view_with_comments_and_mixed_quoting() {
        let sql = "-- header\nCREATE /* c */ view ds.`my view` AS\n-- lead\nSELECT a -- keep\nFROM b # tail\n;\n-- after\n";
        let m = model(sql).unwrap();
        assert_eq!(m.target, parts(&["ds", "my view"]));
        assert_eq!(m.kind, "view");
        assert_eq!(m.query, "SELECT a -- keep\nFROM b");
        assert!(!m.replace);
    }

    #[test]
    fn hyphenated_project_and_split_quoted_parts() {
        let m = model("CREATE TABLE my-proj-1.ds.t AS SELECT 1").unwrap();
        assert_eq!(m.target, parts(&["my-proj-1", "ds", "t"]));
        let m =
            model("create table `my-proj`.`ds`.t as with x as (select 1) select * from x").unwrap();
        assert_eq!(m.target, parts(&["my-proj", "ds", "t"]));
        assert_eq!(m.query, "with x as (select 1) select * from x");
        let m = model("CREATE VIEW t AS (SELECT 1)").unwrap();
        assert_eq!(m.target, parts(&["t"]));
        assert_eq!(m.query, "(SELECT 1)");
    }

    #[test]
    fn semicolons_inside_strings_and_comments_stay_in_the_query() {
        let m =
            model("CREATE VIEW v AS SELECT ';' AS s, \"\"\"a;b\"\"\" AS t -- ;\nFROM x /* ; */")
                .unwrap();
        assert_eq!(
            m.query,
            "SELECT ';' AS s, \"\"\"a;b\"\"\" AS t -- ;\nFROM x"
        );
    }

    #[test]
    fn partition_cluster_and_options() {
        let sql = r#"CREATE OR REPLACE TABLE ds.t
PARTITION BY DATE_TRUNC(DATE(ts), MONTH)
CLUSTER BY a, `b`
OPTIONS(
  description = "It's \"x\"",
  labels = [("team", "data"), ('env', 'prod')],
  partition_expiration_days = 30,
  require_partition_filter = TRUE,
  friendly_name = 'F'
)
AS SELECT CAST(ts AS TIMESTAMP) AS ts, a, b FROM src"#;
        let m = model(sql).unwrap();
        assert_eq!(m.target, parts(&["ds", "t"]));
        assert_eq!(
            m.config,
            vec![
                r#"description: "It's \"x\"""#.to_string(),
                concat!(
                    r#"bigquery: { partitionBy: "DATE_TRUNC(DATE(ts), MONTH)", "#,
                    r#"clusterBy: ["a", "b"], labels: {"team": "data", "env": "prod"}, "#,
                    r#"partitionExpirationDays: 30, requirePartitionFilter: true, "#,
                    r#"additionalOptions: {"friendly_name": "'F'"} }"#
                )
                .to_string(),
            ]
        );
        assert_eq!(m.query, "SELECT CAST(ts AS TIMESTAMP) AS ts, a, b FROM src");
    }

    #[test]
    fn view_options() {
        let m = model("CREATE VIEW v OPTIONS(description=r'''a\\nb''', labels=[]) AS SELECT 1")
            .unwrap();
        assert_eq!(m.config, vec![r#"description: "a\\nb""#.to_string()]);
        let m = model("CREATE VIEW v OPTIONS() AS SELECT 1").unwrap();
        assert!(m.config.is_empty());
        let m =
            model("CREATE VIEW v OPTIONS(description='t\\there \\u00e9 \\x41\\101') AS SELECT 1")
                .unwrap();
        assert_eq!(m.config, vec!["description: \"t\\there é AA\"".to_string()]);
    }

    #[test]
    fn unsafe_or_lossy_statements_are_refused() {
        for sql in [
            "",
            "SELECT 1",
            "INSERT INTO t SELECT 1",
            "CREATE TABLE t (a INT64)",
            "CREATE TABLE t (a INT64) AS SELECT 1",
            "CREATE TABLE IF NOT EXISTS t AS SELECT 1",
            "CREATE TEMP TABLE t AS SELECT 1",
            "CREATE MATERIALIZED VIEW v AS SELECT 1",
            "CREATE OR REPLACE TABLE FUNCTION f() AS SELECT 1",
            "CREATE TABLE t COPY s",
            "CREATE TABLE t LIKE s AS SELECT 1",
            "CREATE TABLE t AS SELECT 1; SELECT 2",
            "CREATE TABLE t AS SELECT 1;;",
            "CREATE TABLE a.b.c.d AS SELECT 1",
            "CREATE TABLE `a..b` AS SELECT 1",
            "CREATE TABLE t AS INSERT INTO x VALUES (1)",
            "CREATE VIEW v PARTITION BY d AS SELECT 1",
            "CREATE TABLE t OPTIONS() PARTITION BY d AS SELECT 1",
            "CREATE TABLE t PARTITION BY DATE(/* c */ ts) AS SELECT 1",
            "CREATE TABLE t PARTITION BY AS SELECT 1",
            "CREATE TABLE t CLUSTER BY a.b AS SELECT 1",
            "CREATE TABLE t OPTIONS(description='a', description='b') AS SELECT 1",
            "CREATE TABLE t OPTIONS(description=b'x') AS SELECT 1",
            "CREATE TABLE t OPTIONS(description=NULL) AS SELECT 1",
            "CREATE TABLE t OPTIONS(description='\\xff') AS SELECT 1",
            "CREATE TABLE t OPTIONS(labels=[('a')]) AS SELECT 1",
            "CREATE TABLE t OPTIONS(labels=[('a','b'),('a','c')]) AS SELECT 1",
            "CREATE TABLE t OPTIONS(partition_expiration_days=-1) AS SELECT 1",
            "CREATE TABLE t OPTIONS(require_partition_filter=maybe) AS SELECT 1",
            "CREATE TABLE t OPTIONS(friendly_name=CONCAT('a', -- c\n'b')) AS SELECT 1",
            "CREATE TABLE t AS SELECT 'unterminated",
            "CREATE TABLE t AS SELECT 1 /* open",
        ] {
            assert_eq!(model(sql), None, "{sql}");
        }
    }

    #[test]
    fn plain_create_without_replace() {
        let m = model(
            "CREATE TABLE ds.t OPTIONS(expiration_timestamp=TIMESTAMP '2030-01-01') AS SELECT 1",
        )
        .unwrap();
        assert!(!m.replace);
        assert_eq!(
            m.config,
            vec![r#"bigquery: { additionalOptions: {"expiration_timestamp": "TIMESTAMP '2030-01-01'"} }"#.to_string()]
        );
    }
}
