//! SQLX at the text boundary. Never evaluate JavaScript or compare masks by position.
use std::borrow::Cow;
use std::collections::BTreeMap;

use kumosql_sql::sqlx::{
    content_sentinel, literal_table_reference, mask_sqlx, masked_template_problem,
    split_sqlx_sections, with_preserved_whitespace, SqlxSectionKind, TableReference,
};

pub(crate) const DYNAMIC: &str =
    "dynamic SQLX expressions can expand to arbitrary SQL; compile the SQLX for this operation";

pub(crate) struct Input<'a> {
    pub sql: Cow<'a, str>,
    pub dynamic: bool,
    original: &'a str,
    body_start: usize,
    body: &'a str,
    blocks: Vec<(SqlxSectionKind, String)>,
    // One entry per distinct interpolation, including repeated uses of the same relation.
    names: BTreeMap<String, String>,
    targets: BTreeMap<String, String>,
}

impl<'a> Input<'a> {
    pub fn new(original: &'a str) -> Result<Self, String> {
        let mut body = original;
        let mut body_start = 0;
        let mut blocks = Vec::new();
        if kumosql_sql::looks_like_sqlx(original) {
            let sections = split_sqlx_sections(original).map_err(|e| format!("SQLX: {e}"))?;
            // Keep the exact surrounding text for source-producing operations. Never silently
            // discard a second SQL section, including one separated by a block inside a literal.
            let mut found = false;
            for section in sections {
                if section.is_block() {
                    blocks.push((section.kind, section.text.trim().to_owned()));
                } else if !section.text.trim().is_empty()
                    && !kumosql_sql::tokenize(&section.text).is_ok_and(|t| t.is_empty())
                {
                    if found {
                        return Err("SQLX: multiple SQL sections around a block".into());
                    }
                    body_start = section.span.start;
                    body = &original[body_start..section.span.end];
                    found = true;
                }
            }
            if !found {
                return Err("SQLX: no SQL body".into());
            }
        }
        let mut input = Self {
            sql: Cow::Borrowed(body),
            dynamic: false,
            original,
            body_start,
            body,
            blocks,
            names: BTreeMap::new(),
            targets: BTreeMap::new(),
        };
        if body.contains("${") {
            let masked = mask_sqlx(body).map_err(|e| format!("SQLX: {e}"))?;
            let mut sql = masked.masked;
            let lower = body.to_ascii_lowercase();
            for item in masked.restorations {
                let key = content_sentinel(&item.original);
                if let Some(TableReference::Target(target)) =
                    literal_table_reference(&item.original)
                {
                    if let Some(path) = target.explicit_path() {
                        input.targets.insert(key.clone(), path);
                    } else {
                        input.dynamic = true;
                    }
                }
                sql = sql.replace(&item.token, &key);
                if input
                    .names
                    .get(&key)
                    .is_some_and(|prev| prev != &item.original)
                    || lower.contains(&key)
                {
                    return Err("SQLX: ambiguous interpolation placeholder".into());
                }
                input.names.insert(key, item.original);
            }
            input.sql = Cow::Owned(sql);
        }
        if let Some(problem) = masked_template_problem(&[&input.sql]) {
            return Err(problem.into());
        }
        if input.interpolated() && !input.dynamic {
            // A reference embedded in an identifier or expression is not a table factor.
            // Computed arguments can also evaluate differently at each occurrence.
            let tables = physical_reads(&input.sql);
            input.dynamic = input.names.iter().any(|(key, original)| {
                (!input.targets.contains_key(key)
                    && !kumosql_sql::sqlx::is_table_reference(original))
                    || tables.get(key).copied().unwrap_or_default()
                        != input.sql.matches(key).count()
            });
        }
        Ok(input)
    }

    pub fn pair(left: &'a str, right: &'a str) -> Result<(Self, Self), String> {
        let l = Self::new(left)?;
        let r = Self::new(right)?;
        if l.blocks != r.blocks {
            return Err(
                "the SQLX files differ outside their SQL (config, js, pre/post operations)".into(),
            );
        }
        // Dynamic fragments can end in a line comment. Compare the entire source before
        // block removal or parsing can discard a significant newline.
        if (l.dynamic || r.dynamic) && left != right {
            return Err(DYNAMIC.into());
        }
        if l.names != r.names {
            return Err(
                "SQLX references differ; their compiled table identities are unknown".into(),
            );
        }
        Ok((l, r))
    }

    /// Only a static query has a known final projection for SQLX output claims.
    pub fn output_keys(&self) -> Vec<crate::tie_determinism::SqlxKey> {
        if self.dynamic {
            return Vec::new();
        }
        crate::tie_determinism::sqlx_keys(&self.blocks)
    }

    pub fn is_sqlx(&self) -> bool {
        !self.blocks.is_empty() || !self.names.is_empty()
    }

    /// Like [`Self::dynamic`], except that standalone calls to literal `ref(...)`/`resolve(...)`
    /// UDFs (`${ref("ds", "udf")}(col)`) are accepted for tie analysis. Non-literal expressions,
    /// targets without an explicit path, embedded identifiers (`d.${ref(...)}`), and bare
    /// value-position references (`SELECT ${ref(...)}`) remain dynamic.
    pub(crate) fn dynamic_for_ties(&self) -> bool {
        if !self.dynamic {
            return false;
        }
        if !self.interpolated() {
            return true;
        }
        let mut counts = physical_reads(&self.sql);
        if let Ok(statements) = kumosql_sql::parse_statements_extended(&self.sql) {
            struct UdfCounter<'a>(&'a mut BTreeMap<String, usize>);
            impl kumosql_sql::ast::Visitor for UdfCounter<'_> {
                fn visit_expr(&mut self, expr: &kumosql_sql::ast::Expr) {
                    if let kumosql_sql::ast::Expr::Function(f) = expr {
                        if !f.no_parens && f.name.0.len() == 1 {
                            let key = f.name.dotted();
                            *self.0.entry(key).or_default() += 1;
                        }
                    }
                }

                fn visit_table_factor(&mut self, factor: &kumosql_sql::ast::TableFactor) {
                    if let kumosql_sql::ast::TableFactor::TableFunction { function, .. } = factor {
                        if !function.no_parens && function.name.0.len() == 1 {
                            let key = function.name.dotted();
                            *self.0.entry(key).or_default() += 1;
                        }
                    }
                }
            }
            let mut counter = UdfCounter(&mut counts);
            for statement in &statements {
                kumosql_sql::ast::walk_statement(statement, &mut counter);
            }
        }
        self.names.iter().any(|(key, original)| {
            let valid_ref = self.targets.contains_key(key)
                || matches!(
                    literal_table_reference(original),
                    Some(TableReference::SelfRef)
                );
            !valid_ref
                || counts.get(key).copied().unwrap_or_default() != self.sql.matches(key).count()
        })
    }

    pub fn static_query(&self) -> bool {
        self.interpolated() && !self.dynamic && self.blocks.is_empty()
    }

    pub fn interpolated(&self) -> bool {
        !self.names.is_empty()
    }

    /// Concrete consumers need a caller-supplied relation. Only bind exact, simple literal
    /// targets, never infer a physical name for self() or a computed reference.
    pub fn concrete(&self, known: impl Fn(&str) -> bool) -> Result<Cow<'_, str>, String> {
        if self.dynamic {
            return Err(DYNAMIC.into());
        }
        let mut sql = Cow::Borrowed(self.sql.as_ref());
        let mut bound = BTreeMap::new();
        for key in self.names.keys() {
            if known(key) {
                continue;
            }
            let target = self
                .targets
                .get(key)
                .filter(|t| {
                    known(t)
                        && t.split('.').all(|part| {
                            !part.is_empty()
                                && part
                                    .bytes()
                                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
                        })
                })
                .ok_or("SQLX: a relation has no exact binding in the supplied tables")?;
            if bound
                .insert(target, self.sql.matches(key).count())
                .is_some()
            {
                return Err("SQLX: distinct references would share one binding".into());
            }
            // The mask preserves existing backticks. Normalize a whole quoted
            // key before quoting its concrete replacement exactly once.
            sql = Cow::Owned(
                sql.replace(&format!("`{key}`"), key)
                    .replace(key, &format!("`{target}`")),
            );
        }
        if !bound.is_empty() {
            // A CTE can capture a short target, or an existing plain table can collapse
            // two unrelated inputs. Neither is an exact binding.
            // A preexisting read can mask a captured substitution in the final count.
            let original = physical_reads(&self.sql);
            let reads = physical_reads(&sql);
            if bound.into_iter().any(|(target, count)| {
                original.contains_key(target) || reads.get(target) != Some(&count)
            }) {
                return Err("SQLX: ambiguous or shadowed table binding".into());
            }
        }
        Ok(sql)
    }

    /// Only for relation references. A dynamic mask can include a generated connective,
    /// so operations on such inputs keep the original text untouched instead.
    pub fn restore(&self, mut text: String) -> String {
        for (key, original) in &self.names {
            text = text
                .replace(&format!("`{key}`"), original)
                .replace(key, original);
        }
        text
    }

    pub fn document(&self, text: String) -> String {
        if self.dynamic {
            return self.original.into();
        }
        let restored = self.restore(text);
        if self.blocks.is_empty() {
            return restored;
        }
        let mut out = self.original.to_owned();
        out.replace_range(
            self.body_start..self.body_start + self.body.len(),
            &with_preserved_whitespace(self.body, &restored),
        );
        out
    }

    /// Preserve opaque identities while looking up declared columns for literal refs.
    pub fn bindings<T: Clone>(
        &self,
        tables: &indexmap::IndexMap<String, T>,
    ) -> Option<indexmap::IndexMap<String, T>> {
        let mut out = None;
        for (key, target) in &self.targets {
            if let Some(columns) = tables.get(target) {
                if !tables.contains_key(key) {
                    out.get_or_insert_with(|| tables.clone())
                        .insert(key.clone(), columns.clone());
                }
            }
        }
        out
    }

    /// `writes` with each reference and the table it is bound to written together:
    /// [`Self::schema`] gives both names the table's declared facts, and both name one stored
    /// table, so a write through either name breaks the facts of both.
    pub(crate) fn aliased_writes(
        &self,
        writes: &crate::statement_premises::Writes,
    ) -> crate::statement_premises::Writes {
        let base = |k: &str| k.rsplit('.').next().unwrap_or(k).to_lowercase();
        let mut out = writes.clone();
        for (key, target) in &self.targets {
            let (k, t) = (base(key), base(target));
            for (from, to) in [
                (&writes.rows, &mut out.rows),
                (&writes.schema, &mut out.schema),
            ] {
                if from.contains(&k) || from.contains(&t) {
                    to.insert(k.clone());
                    to.insert(t.clone());
                }
            }
        }
        out
    }

    pub fn schema(&self, schema: &crate::ProverSchema) -> Option<crate::ProverSchema> {
        self.bindings(&schema.tables)
            .map(|tables| crate::ProverSchema { tables })
    }

    pub fn restore_witness(
        &self,
        mut witness: crate::smt::Counterexample,
    ) -> crate::smt::Counterexample {
        if self.interpolated() {
            witness.tables = witness
                .tables
                .into_iter()
                .map(|(k, v)| (self.restore(k), v))
                .collect();
            witness.columns = witness
                .columns
                .into_iter()
                .map(|(k, v)| (self.restore(k), v))
                .collect();
            witness.description = self.restore(witness.description);
        }
        witness
    }

    fn restore_conditions(&self, conditions: &mut [crate::smt::Condition]) {
        for condition in conditions {
            condition.table = self.restore(std::mem::take(&mut condition.table));
            condition.parent = condition.parent.take().map(|p| self.restore(p));
            condition.text = self.restore(std::mem::take(&mut condition.text));
            condition.check_sql = self.restore(std::mem::take(&mut condition.check_sql));
        }
    }

    pub fn restore_assumptions(&self, assumptions: &mut [String]) {
        for fact in assumptions {
            *fact = self.restore(std::mem::take(fact));
        }
    }

    pub fn restore_smt(&self, out: &mut crate::SmtEquivalenceResult) {
        if self.interpolated() {
            self.restore_assumptions(&mut out.assumptions);
            out.normalized_left = out.normalized_left.take().map(|s| self.restore(s));
            out.normalized_right = out.normalized_right.take().map(|s| self.restore(s));
            out.counterexample = out.counterexample.take().map(|w| self.restore_witness(w));
            self.restore_conditions(&mut out.conditions);
        }
    }

    pub fn restore_equivalence(&self, out: &mut crate::EquivalenceResult) {
        if self.interpolated() {
            self.restore_assumptions(&mut out.assumptions);
            self.restore_assumptions(&mut out.conditional_assumptions);
            out.normalized_left = out.normalized_left.take().map(|s| self.restore(s));
            out.normalized_right = out.normalized_right.take().map(|s| self.restore(s));
            out.left_fingerprint = out.normalized_left.as_deref().map(crate::util::fingerprint);
            out.right_fingerprint = out
                .normalized_right
                .as_deref()
                .map(crate::util::fingerprint);
            out.counterexample = out.counterexample.take().map(|w| self.restore_witness(w));
            self.restore_conditions(&mut out.conditions);
        }
    }
}

fn physical_reads(sql: &str) -> BTreeMap<String, usize> {
    let mut reads = BTreeMap::new();
    if let Ok(mut statements) = kumosql_sql::parse_statements_extended(sql) {
        for statement in &mut statements {
            statement.visit_tables_mut(&mut |factor, cte| {
                if let kumosql_sql::ast::TableFactor::Table { name, .. } = factor {
                    if !cte {
                        *reads.entry(name.dotted()).or_default() += 1;
                    }
                }
            });
        }
    }
    reads
}

#[cfg(test)]
mod read_replay {
    use super::*;

    #[test]
    fn nested_reads_prevent_ambiguous_binding() {
        let input = Input::new(
            "SELECT SUM(1) OVER (PARTITION BY (SELECT MAX(id) FROM orders)) FROM ${ref('orders')}",
        )
        .unwrap();
        assert!(input.static_query());
        assert!(input.concrete(|t| t == "orders").is_err());
    }

    #[test]
    fn nested_references_obey_cte_scope() {
        let input =
            Input::new("FROM t |> SELECT * REPLACE ((SELECT MAX(id) FROM ${ref('orders')}) AS id)")
                .unwrap();
        assert!(input.static_query());
        let sql = input.concrete(|t| t == "orders").unwrap();
        assert!(sql.contains("FROM `orders`"));
        let shadow = Input::new(
            "WITH orders AS (SELECT 1 AS id) FROM t |> SELECT * REPLACE ((SELECT MAX(id) FROM ${ref('orders')}) AS id)",
        ).unwrap();
        assert!(shadow.static_query());
        assert!(shadow.concrete(|t| t == "orders").is_err());
    }

    #[test]
    fn captured_ref_cannot_be_offset_by_a_plain_read() {
        let input = Input::new(
            "SELECT * FROM orders UNION ALL (WITH orders AS (SELECT 1 AS id) SELECT * FROM ${ref('orders')})",
        ).unwrap();
        assert!(input.static_query());
        assert!(input.concrete(|t| t == "orders").is_err());
    }

    #[test]
    #[ignore = "compare parsed before/after queries and SQLX decisions in Lean"]
    fn tree_observations() {
        for sql in [
            "SELECT * FROM ${ref('orders')}",
            "SELECT * FROM ${ref('orders')} UNION ALL SELECT * FROM ${ref('orders')}",
            "WITH orders AS (SELECT 1 AS id) SELECT * FROM ${ref('orders')}",
            "WITH orders AS (SELECT * FROM ${ref('orders')}) SELECT * FROM orders",
            "WITH RECURSIVE orders AS (SELECT * FROM ${ref('orders')}) SELECT * FROM orders",
            "WITH a AS (SELECT * FROM ${ref('orders')}), orders AS (SELECT * FROM a) SELECT * FROM orders",
            "WITH orders AS (SELECT 1 AS id), a AS (SELECT * FROM ${ref('orders')}) SELECT * FROM a",
            "SELECT * FROM orders UNION ALL (WITH orders AS (SELECT 1 AS id) SELECT * FROM ${ref('orders')})",
            "SELECT SUM(1) OVER (PARTITION BY (SELECT MAX(id) FROM orders)) FROM ${ref('orders')}",
            "FROM t |> SELECT * REPLACE ((SELECT MAX(id) FROM ${ref('orders')}) AS id)",
            "WITH orders AS (SELECT 1 AS id) FROM t |> SELECT * REPLACE ((SELECT MAX(id) FROM ${ref('orders')}) AS id)",
            "SELECT ARRAY_AGG(id ORDER BY (SELECT MAX(id) FROM ${ref('orders')})) FROM t",
            "SELECT * FROM t FOR SYSTEM_TIME AS OF (SELECT ts FROM ${ref('orders')})",
            "SELECT 1 LIMIT (SELECT id FROM ${ref('orders')})",
            "FROM t |> ASSERT EXISTS(SELECT * FROM ${ref('orders')})",
            "SELECT * FROM tvf(TABLE ${ref('orders')})",
            "WITH orders AS (SELECT 1) SELECT * FROM d.orders, ${ref('orders')}",
            "SELECT 1 GROUP BY ROLLUP((SELECT id FROM ${ref('orders')}))",
            "SELECT ${ref('orders')} FROM ${ref('orders')}",
            "SELECT * FROM d.${ref('orders')}",
        ] {
            let input = Input::new(sql).unwrap();
            let key = content_sentinel("${ref('orders')}");
            assert_eq!(input.names.len(), 1);
            assert_eq!(input.targets[&key], "orders");
            let after = input.sql.replace(&key, "`orders`");
            let parsed = |s: &str| kumosql_sql::parse_statements_extended(s).unwrap();
            let row = (
                &key, &input.sql, parsed(&input.sql), parsed(&after),
                physical_reads(&input.sql), physical_reads(&after),
                input.dynamic, input.concrete(|name| name == "orders").is_ok(),
            );
            println!("READ_TREE {}", serde_json::to_string(&row).unwrap());
        }
    }

    #[test]
    fn computed_object_properties_cannot_supply_bindings() {
        for text in [
            "${ref({name:'orders', extra: f()})}",
            "${resolve({name:'orders', extra: 'x'})}",
            "${ref({name: f(), name: 'orders'})}",
            "${ref({name: 'orders', schema: expression})}",
        ] {
            let sql = format!("SELECT * FROM {text}");
            let input = Input::new(&sql).unwrap();
            assert!(input.dynamic, "{text}");
            assert!(input.targets.is_empty(), "{text}");
            assert!(input.concrete(|_| true).is_err(), "{text}");
            assert!(Input::pair(&sql, &format!("{sql} WHERE TRUE")).is_err());
        }
    }

    #[test]
    fn concrete_quotes_each_reference_once() {
        let sql = "SELECT * FROM `${ref('orders')}` a JOIN ${ref('orders')} b ON TRUE";
        let input = Input::new(sql).unwrap();
        assert_eq!(
            input.concrete(|k| k == "orders").unwrap(),
            "SELECT * FROM `orders` a JOIN `orders` b ON TRUE"
        );
        let captured =
            Input::new("WITH orders AS (SELECT 1) SELECT * FROM `${ref('orders')}`").unwrap();
        assert!(captured.concrete(|k| k == "orders").is_err());
    }

    #[test]
    #[ignore = "compare concrete SQLX substitution with Lean"]
    fn substitution_observations() {
        for (sql, attempt) in [
            ("SELECT * FROM ${ref('orders')}", Some("SELECT * FROM `orders`")),
            ("SELECT * FROM `${ref('orders')}`", Some("SELECT * FROM `orders`")),
            ("SELECT * FROM `${ref('orders')}` a JOIN ${ref('orders')} b ON TRUE", Some("SELECT * FROM `orders` a JOIN `orders` b ON TRUE")),
            ("SELECT * FROM ${ref('orders')} a JOIN ${resolve('items')} b ON TRUE", Some("SELECT * FROM `orders` a JOIN `items` b ON TRUE")),
            ("WITH orders AS (SELECT 1) SELECT * FROM `${ref('orders')}`", Some("WITH orders AS (SELECT 1) SELECT * FROM `orders`")),
            ("SELECT * FROM orders UNION ALL (WITH orders AS (SELECT 1) SELECT * FROM ${ref('orders')})", Some("SELECT * FROM orders UNION ALL (WITH orders AS (SELECT 1) SELECT * FROM `orders`)")),
            ("SELECT * FROM ${ref('orders')} a JOIN orders b ON TRUE", Some("SELECT * FROM `orders` a JOIN orders b ON TRUE")),
            ("SELECT * FROM ${ref('orders')} a JOIN ${resolve('orders')} b ON TRUE", None),
            ("SELECT * FROM ${ref('nope')}", None),
            ("SELECT * FROM ${ref('bad/name')}", None),
            ("SELECT * FROM ${ref('odd-name')}", Some("SELECT * FROM `odd-name`")),
            ("SELECT * FROM ${self()}", None),
            ("SELECT ${ref('orders')} FROM ${ref('orders')}", None),
            ("SELECT * FROM ${ref({name:'orders'})}", Some("SELECT * FROM `orders`")),
            ("SELECT * FROM ${ref({name:'orders', extra: f()})}", None),
            ("SELECT * FROM ${resolve({name:'orders', extra: 'x'})}", None),
            ("SELECT * FROM ${ref('orders' + suffix)}", None),
            ("SELECT * FROM ${ref('s','orders')}", Some("SELECT * FROM `s.orders`")),
            ("SELECT * FROM ${ref('bad..path')}", None),
            ("SELECT * FROM ${ref('p','s','orders')}", Some("SELECT * FROM `p.s.orders`")),
            ("SELECT * FROM ${resolve({project:'p',dataset:'s',name:'orders'})}", Some("SELECT * FROM `p.s.orders`")),
            ("SELECT * FROM ${ref({database:'p',project:'other',schema:'s',dataset:'other',name:'orders'})}", Some("SELECT * FROM `p.s.orders`")),
            ("SELECT * FROM ${ref({database:'p',name:'orders'})}", None),
            ("SELECT * FROM ${ref({project:'p',name:'orders'})}", None),
            ("SELECT * FROM ${ref('a.b.c.orders')}", None),
            ("SELECT * FROM ${ref(' orders')}", None),
            ("SELECT * FROM ${ref({name:42})}", None),
            ("SELECT * FROM ${ref({schema:'s'})}", None),
            ("SELECT 1", Some("SELECT 1")),
            ("SELECT * FROM ${self()}", Some("<masked>")),
        ] {
            let input = Input::new(sql).unwrap();
            let mut known = vec!["orders","items","bad/name","bad..path","odd-name","s.orders","p.orders","p.s.orders","a.b.c.orders"," orders"];
            let attempt = if attempt == Some("<masked>") {
                known.push(input.names.keys().next().unwrap());
                Some(input.sql.as_ref())
            } else {
                attempt
            };
            let result = input.concrete(|t| known.contains(&t)).ok();
            let parsed = |s: &str| kumosql_sql::parse_statements_extended(s).unwrap();
            let row = (
                &input.sql, &input.names, &input.targets, &known, parsed(&input.sql),
                attempt, attempt.map(parsed), input.dynamic, result,
            );
            println!("SUBSTITUTION {}", serde_json::to_string(&row).unwrap());
        }
    }

    // Fixed inputs only. Lean supplies the expected scope paths independently.
    #[test]
    #[ignore = "consumed by experiments/check_lean.py"]
    fn observations() {
        for (i, sql) in [
            "SELECT * FROM x JOIN x AS b ON TRUE",
            "WITH X AS (SELECT * FROM x) SELECT * FROM x",
            "WITH RECURSIVE X AS (SELECT * FROM x) SELECT * FROM x",
            "WITH a AS (SELECT * FROM b), b AS (SELECT * FROM a) SELECT * FROM b",
            "WITH RECURSIVE a AS (SELECT * FROM b), b AS (SELECT * FROM a) SELECT * FROM b",
            "WITH X AS (SELECT 1) SELECT * FROM `d.x`",
            "WITH X AS (SELECT 1) SELECT * FROM (SELECT * FROM x)",
            "SELECT * FROM x; SELECT * FROM x",
        ]
        .iter()
        .enumerate()
        {
            assert!(kumosql_sql::parse_statements_extended(sql).is_ok());
            let reads = physical_reads(sql);
            println!("VISIT {i} {}", reads.len());
            for (path, count) in reads {
                println!("PHYSICAL {i} {path} {count}");
            }
        }
        for (i, sql) in [
            "SELECT * FROM ${ref('orders')}",
            "SELECT * FROM ${ref('orders')} UNION ALL SELECT * FROM ${ref('orders')}",
            "SELECT ${ref('orders')}",
            "SELECT * FROM d.${ref('orders')}",
            "SELECT ${ref('orders')} FROM ${ref('orders')}",
        ]
        .iter()
        .enumerate()
        {
            let input = Input::new(sql).unwrap();
            let key = content_sentinel("${ref('orders')}");
            assert_eq!(input.names.len(), 1);
            assert_eq!(input.targets[&key], "orders");
            let count = physical_reads(&input.sql).get(&key).copied().unwrap_or(0);
            println!(
                "DYNAMIC {i} {key} {count} {} {:?}",
                input.dynamic, input.sql
            );
        }
    }
}
