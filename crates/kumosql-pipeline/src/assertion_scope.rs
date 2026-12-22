//! Read what a model's `assertions` config claims, keeping the text, the place and every unknown.
//!
//! The loader's flat lists ([`crate::Model::non_null`] and friends) hold only what was a literal.
//! This module builds the [`AssertionScope`] beside them: one claim per entry as written, each
//! with its expression and, for `.sqlx` source, its place, and a computed entry kept as
//! unresolved instead of dropped. Nothing here guesses what a computed entry would have said.

use kumosql_sql::{SqlxAssertionItem, SqlxAssertionKind, SqlxConfig};
use serde_json::{Map, Value};

use crate::types::{
    AssertionClaim, AssertionClaimKind, AssertionScope, ClaimOrigin, DisabledState, SourceSpan,
};

/// Where the config block of a `.sqlx` file sits in the file, so claims can be placed.
pub(crate) struct ConfigPlace<'a> {
    pub path: &'a str,
    /// The text of the whole file.
    pub file: &'a str,
    /// Byte offset of the config block (the text given to the config parser) in `file`.
    pub offset: usize,
}

pub(crate) fn disabled_state(config: &SqlxConfig) -> DisabledState {
    if config.computed.iter().any(|k| k == "disabled") {
        DisabledState::Unknown
    } else if config.disabled == Some(true) {
        DisabledState::Disabled
    } else {
        DisabledState::Enabled
    }
}

fn config_key(kind: SqlxAssertionKind, top_level: bool) -> String {
    match kind {
        SqlxAssertionKind::Block => "assertions",
        SqlxAssertionKind::NonNull => "assertions.nonNull",
        SqlxAssertionKind::UniqueKey if top_level => "uniqueKey",
        SqlxAssertionKind::UniqueKey => "assertions.uniqueKey",
        SqlxAssertionKind::UniqueKeys => "assertions.uniqueKeys",
        SqlxAssertionKind::RowConditions => "assertions.rowConditions",
    }
    .to_string()
}

fn claim_of(
    item: &SqlxAssertionItem,
    top_level: bool,
    place: Option<&ConfigPlace<'_>>,
) -> AssertionClaim {
    let span = place.and_then(|p| {
        let range = item.span.as_ref()?;
        SourceSpan::of_bytes(p.path, p.file, p.offset + range.start, p.offset + range.end)
    });
    AssertionClaim {
        kind: match item.kind {
            SqlxAssertionKind::Block => AssertionClaimKind::Block,
            SqlxAssertionKind::NonNull => AssertionClaimKind::NonNull,
            SqlxAssertionKind::UniqueKey => AssertionClaimKind::UniqueKey,
            SqlxAssertionKind::UniqueKeys => AssertionClaimKind::UniqueKeys,
            SqlxAssertionKind::RowConditions => AssertionClaimKind::RowCondition,
        },
        origin: ClaimOrigin::InlineConfig,
        config_key: config_key(item.kind, top_level),
        columns: item.columns.clone(),
        condition: item.condition.clone(),
        expression: Some(item.expression.clone()),
        span,
        unresolved: item.unresolved.clone(),
        derived_from: None,
    }
}

/// The claims of a config read from source. `place` is `None` when the config text is not the
/// file's own (a `.js` action's config is rebuilt from values), so no claim has a span.
pub(crate) fn scope_from_config(
    config: &SqlxConfig,
    place: Option<&ConfigPlace<'_>>,
    unreadable: bool,
) -> AssertionScope {
    let mut scope = AssertionScope {
        claims: config
            .assertions
            .items
            .iter()
            .map(|item| claim_of(item, false, place))
            .collect(),
        merge_key: config
            .merge_key
            .as_ref()
            .map(|item| claim_of(item, true, place)),
        config_unreadable: false,
        model_disabled: disabled_state(config),
    };
    if unreadable {
        // The block could not be read as an object, so a claim may be written that was not seen.
        scope.config_unreadable = true;
        scope.claims.push(AssertionClaim {
            kind: AssertionClaimKind::Block,
            origin: ClaimOrigin::InlineConfig,
            config_key: "assertions".to_string(),
            columns: Vec::new(),
            condition: None,
            expression: None,
            span: None,
            unresolved: Some(
                "the config block could not be read as an object, so which assertions it states is not known"
                    .to_string(),
            ),
            derived_from: None,
        });
    }
    scope
}

/// A claim of a compiled graph, whose values are already evaluated.
fn compiled_claim(
    kind: AssertionClaimKind,
    config_key: &str,
    origin: ClaimOrigin,
    read: Result<(Vec<String>, Option<String>), String>,
    value: &Value,
) -> AssertionClaim {
    let (columns, condition, unresolved) = match read {
        Ok((columns, condition)) => (columns, condition, None),
        Err(reason) => (Vec::new(), None, Some(reason)),
    };
    AssertionClaim {
        kind,
        origin,
        config_key: config_key.to_string(),
        columns,
        condition,
        expression: Some(value.to_string()),
        span: None,
        unresolved,
        derived_from: None,
    }
}

pub(crate) fn compiled_key(value: &Value) -> Result<Vec<String>, String> {
    match value {
        Value::String(s) if !s.trim().is_empty() => Ok(vec![s.clone()]),
        Value::Array(items)
            if !items.is_empty()
                && items
                    .iter()
                    .all(|c| c.as_str().is_some_and(|s| !s.trim().is_empty())) =>
        {
            Ok(items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect())
        }
        _ => Err("not a column name or a non-empty list of column names".to_string()),
    }
}

fn compiled_list(value: &Value) -> Vec<&Value> {
    match value {
        Value::Array(items) => items.iter().collect(),
        other => vec![other],
    }
}

/// The claims of a compiled graph table's `assertions` block and top-level `uniqueKey`.
pub(crate) fn scope_from_compiled(
    asserted: &Map<String, Value>,
    merge_key: Option<&Value>,
    disabled: DisabledState,
) -> AssertionScope {
    let origin = ClaimOrigin::CompiledConfig;
    let mut claims = Vec::new();
    if let Some(value) = asserted.get("nonNull") {
        for entry in compiled_list(value) {
            let read = match entry.as_str() {
                Some(s) => Ok((vec![s.to_string()], None)),
                None => Err("the entry is not a string".to_string()),
            };
            claims.push(compiled_claim(
                AssertionClaimKind::NonNull,
                "assertions.nonNull",
                origin,
                read,
                entry,
            ));
        }
    }
    if let Some(value) = asserted.get("uniqueKey") {
        claims.push(compiled_claim(
            AssertionClaimKind::UniqueKey,
            "assertions.uniqueKey",
            origin,
            compiled_key(value).map(|k| (k, None)),
            value,
        ));
    }
    if let Some(Value::Array(entries)) = asserted.get("uniqueKeys") {
        for entry in entries {
            let key = match entry {
                Value::Object(m) => match m.get("uniqueKey") {
                    Some(inner) => compiled_key(inner),
                    None => Err("a `uniqueKeys` entry names no `uniqueKey`".to_string()),
                },
                other => compiled_key(other),
            };
            claims.push(compiled_claim(
                AssertionClaimKind::UniqueKeys,
                "assertions.uniqueKeys",
                origin,
                key.map(|k| (k, None)),
                entry,
            ));
        }
    } else if let Some(other) = asserted.get("uniqueKeys") {
        claims.push(compiled_claim(
            AssertionClaimKind::UniqueKeys,
            "assertions.uniqueKeys",
            origin,
            Err("`uniqueKeys` is not a list".to_string()),
            other,
        ));
    }
    if let Some(value) = asserted.get("rowConditions") {
        for entry in compiled_list(value) {
            let read = match entry.as_str() {
                Some(s) => Ok((Vec::new(), Some(s.to_string()))),
                None => Err("the entry is not a string".to_string()),
            };
            claims.push(compiled_claim(
                AssertionClaimKind::RowCondition,
                "assertions.rowConditions",
                origin,
                read,
                entry,
            ));
        }
    }
    AssertionScope {
        claims,
        merge_key: merge_key.map(|value| {
            compiled_claim(
                AssertionClaimKind::UniqueKey,
                "uniqueKey",
                origin,
                compiled_key(value).map(|k| (k, None)),
                value,
            )
        }),
        config_unreadable: false,
        model_disabled: disabled,
    }
}

/// A claim recognized from the SQL of a generated assertion action of a compiled graph.
pub(crate) fn generated_claim(
    kind: AssertionClaimKind,
    columns: Vec<String>,
    assertion_key: &str,
) -> AssertionClaim {
    AssertionClaim {
        kind,
        origin: ClaimOrigin::GeneratedAssertionSql,
        config_key: match kind {
            AssertionClaimKind::NonNull => "assertions.nonNull",
            _ => "assertions.uniqueKey",
        }
        .to_string(),
        columns,
        condition: None,
        expression: None,
        span: None,
        unresolved: None,
        derived_from: Some(assertion_key.to_string()),
    }
}
