//! Single-body SQLX inputs. Keep positional masks inside the transformation. Proofs, cost
//! callbacks and returned SQL must see restored expressions, including in intermediate steps.

use kumosql_pipeline::{templates::RefResolver, Target};
use kumosql_sql::sqlx::{
    is_relation_reference, with_preserved_whitespace, RefFunction, SqlxSectionKind,
};
use kumosql_sql::{looks_like_sqlx, mask_sqlx, restore_sqlx, split_sqlx_sections, MaskedSqlx};

pub(crate) struct Input<'a> {
    prefix: &'a str,
    body: &'a str,
    suffix: &'a str,
    mask: Option<MaskedSqlx>,
    config: Option<&'a str>,
    has_operations: bool,
}

impl<'a> Input<'a> {
    pub fn new(sql: &'a str) -> Option<Self> {
        if !looks_like_sqlx(sql) {
            return Some(Self {
                prefix: "",
                body: sql,
                suffix: "",
                mask: None,
                config: None,
                has_operations: false,
            });
        }
        let mut input = None;
        let mut config = None;
        let mut has_operations = false;
        for section in split_sqlx_sections(sql).ok()? {
            match section.kind {
                SqlxSectionKind::Config => {
                    config = Some(&sql[section.span.start..section.span.end]);
                    continue;
                }
                SqlxSectionKind::Js => continue,
                SqlxSectionKind::Sql if section.text.trim().is_empty() => continue,
                SqlxSectionKind::Sql => (),
                _ => {
                    has_operations = true;
                    continue;
                }
            }
            let mask = mask_sqlx(&section.text).ok()?;
            if kumosql_sql::tokenize(&mask.masked).ok()?.is_empty() {
                continue; // comments between blocks
            }
            if input.is_some() {
                return None; // never stitch queries across intervening blocks
            }
            input = Some((section.span, mask));
        }
        let (span, mask) = input?;
        Some(Self {
            prefix: &sql[..span.start],
            body: &sql[span.start..span.end],
            suffix: &sql[span.end..],
            mask: Some(mask),
            config,
            has_operations,
        })
    }

    pub fn masked(&self) -> &str {
        self.mask.as_ref().map_or(self.body, |m| &m.masked)
    }

    pub fn restore(&self, text: String) -> Option<String> {
        let Some(mask) = &self.mask else {
            return Some(text);
        };
        let body = restore_sqlx(mask, &text).ok()?;
        // A conditional "AND ..." must not become the only term after WHERE. Re-mask
        // to check that each expression still supplies the same SQL connective, even
        // when the rewrite moved it and therefore changed its ordinal.
        if mask.restorations.iter().any(|r| r.pattern != r.token) {
            let anchors = |m: &MaskedSqlx| {
                let mut anchors: Vec<_> = m
                    .restorations
                    .iter()
                    .map(|r| (r.original.clone(), r.pattern.replace(&r.token, "")))
                    .collect();
                anchors.sort();
                anchors
            };
            if anchors(mask) != anchors(&mask_sqlx(&body).ok()?) {
                return None;
            }
        }
        let body = with_preserved_whitespace(self.body, &body);
        Some(format!("{}{}{}", self.prefix, body, self.suffix))
    }

    pub fn same_blocks(&self, other: &Self) -> bool {
        self.prefix == other.prefix && self.suffix == other.suffix
    }

    pub fn config(&self) -> Option<kumosql_sql::SqlxConfig> {
        kumosql_sql::parse_sqlx_config(self.config?).ok()
    }

    /// Execution and graph analysis need actual table identities. Only substitute literal
    /// relations in table positions. Never execute JavaScript, select a branch of a dynamic
    /// expression or ignore an operations block that could read or change a table.
    pub fn static_sql(&self, resolver: &RefResolver, own: Option<&Target>) -> Option<String> {
        let Some(mask) = &self.mask else {
            return Some(self.body.to_owned());
        };
        if self.has_operations {
            return None;
        }
        if mask.restorations.is_empty() {
            return Some(self.body.to_owned());
        }
        let tables: Vec<_> = kumosql_sql::parse_statements(&mask.masked)
            .ok()?
            .iter()
            .filter_map(|s| s.query())
            .flat_map(crate::ast_util::collect_refs)
            .map(|(name, _, _)| name.dotted())
            .collect();
        let mut sql = mask.masked.clone();
        for item in &mask.restorations {
            if !is_relation_reference(&item.original) || !tables.contains(&item.token) {
                return None;
            }
            let call = mask
                .refs
                .iter()
                .find(|r| !r.nested && r.token == item.token)?;
            let target = if call.function == RefFunction::SelfRef {
                if let Some(target) = own {
                    target.clone()
                } else {
                    let config = self.config()?;
                    Target::new(
                        config.database.unwrap_or_default(),
                        config.schema.unwrap_or_default(),
                        config.name?,
                    )
                }
            } else {
                call.target()?; // no computed arguments or unsupported arities
                let (_, args) = call.text.split_once('(')?;
                resolver.resolve_args(args.strip_suffix(')')?).ok()?
            };
            if target.name.is_empty() || target.key().contains(['`', '\\']) {
                return None;
            }
            sql = sql.replace(&item.token, &target.sql());
        }
        Some(sql)
    }
}

pub(crate) fn resolver<'a>(keys: impl Iterator<Item = &'a String>) -> RefResolver {
    let mut resolver = RefResolver::default();
    for key in keys {
        let target = Target::from_key(key);
        resolver
            .known
            .entry(target.name.clone())
            .or_default()
            .push(target);
    }
    resolver
}
