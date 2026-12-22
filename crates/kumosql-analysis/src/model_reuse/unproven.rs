//! What a run can offer when it may not apply a replacement: the SQL, what is missing, and a
//! read-only query to check it with.

use kumosql_prover::admission::{Admission, AdmissionPolicy, AdmissionReason};
use kumosql_sql::printer::query_to_sql_compact;
use serde::{Deserialize, Serialize};

use super::*;

/// A replacement that may **not** be used as it is: it is not proven, or its proof is not
/// admitted. Never apply it before its checks pass.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnprovenReuse {
    /// The replacement query, reading the model by its name.
    pub sql: String,
    /// The replacement with the model's definition substituted for its name.
    pub inlined_sql: String,
    /// What the replacement still rests on and was not established or admitted.
    pub premise: String,
    /// The premises of a proof that was found and not admitted, one by one.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing: Vec<MissingPremise>,
    /// What the rest of the replacement rests on.
    pub assumptions: Vec<String>,
    /// Queries whose `violations` is zero when the replacement agrees with the query on the
    /// current data, or when the premise a proof lacked holds on it.
    pub checks: Vec<String>,
    /// Why the rest of the replacement is not admitted under the given flags either.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_admitted: Option<String>,
}

/// One premise a proof rests on that the run did not admit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MissingPremise {
    pub premise: String,
    /// The `--admit` categories that grant it, comma-separated; absent when none does.
    pub admit: Option<String>,
}

/// The reasons of a refused admission, each with the categories that would lift it: `decide` is
/// asked again with them added to `policy`.
pub(super) fn missing_premises(
    refused: &Admission,
    policy: &AdmissionPolicy,
    decide: impl Fn(AdmissionPolicy) -> Admission,
) -> Vec<MissingPremise> {
    if refused.permitted {
        return Vec::new();
    }
    let with = |error_scope: bool, facts: bool| {
        decide(AdmissionPolicy {
            accept_error_scope: policy.accept_error_scope || error_scope,
            authorized_facts: policy.authorized_facts || facts,
            authorized_column_types: policy.authorized_column_types || facts,
        })
    };
    let (universal, data, both) = (with(true, false), with(false, true), with(true, true));
    let lifts = |a: &Admission, r: &AdmissionReason| a.permitted || !a.reasons.contains(r);
    refused
        .reasons
        .iter()
        .map(|r| MissingPremise {
            premise: r.detail.clone(),
            admit: [
                (&universal, "universal"),
                (&data, "data"),
                (&both, "universal,data"),
            ]
            .into_iter()
            .find(|(a, _)| lifts(a, r))
            .map(|(_, category)| category.to_string()),
        })
        .collect()
}

/// `model` with every output explicitly named, so that a replacement can read each by name.
pub(super) fn name_outputs(model: &mut Query) {
    if let SetExpr::Select(select) = &mut model.body {
        for item in &mut select.projection {
            let name = item.output_name();
            if let (SelectItem::Expr { alias, .. }, Some(name)) = (item, name) {
                alias.get_or_insert_with(|| Ident::new(name));
            }
        }
    }
}

/// The offer for a `proven_not_admitted` result, over the query and model as they were given.
pub(super) fn not_admitted(
    query_sql: &str,
    model_sql: &str,
    options: &ReuseOptions,
    found: &ModelReuse,
) -> Option<Box<UnprovenReuse>> {
    let sql = found.candidate.clone()?;
    let query = query_to_sql_compact(&plain(query_sql).ok()?);
    // a proof over CTEs read as shared relations names those relations: substitute the model
    let inlined = match &found.inlined_sql {
        Some(inlined) if !inlined.contains(SHARED_PREFIX) => inlined.clone(),
        _ => {
            let mut model = parse_one(model_sql).ok()?;
            name_outputs(&mut model);
            inline_parsed(
                &parse_one(&sql).ok()?,
                &options.model_name.to_lowercase(),
                &model,
            )
        }
    };
    let premise = found
        .missing
        .iter()
        .map(|m| match &m.admit {
            Some(category) => format!("{} (--admit {category})", m.premise),
            None => format!("{} (no --admit category grants this)", m.premise),
        })
        .collect::<Vec<_>>()
        .join("; ");
    Some(Box::new(UnprovenReuse {
        premise: if premise.is_empty() {
            found.reason.clone()
        } else {
            premise
        },
        missing: found.missing.clone(),
        assumptions: found.assumptions.clone(),
        checks: vec![same_rows_check(&query, &inlined)],
        inlined_sql: inlined,
        sql,
        not_admitted: None,
    }))
}

/// `violations` counts the rows `query` and `replacement` do not return equally often.
fn same_rows_check(query: &str, replacement: &str) -> String {
    format!(
        "WITH kumosql_current AS ({query}), kumosql_proposed AS ({replacement}) \
         SELECT COUNT(*) AS violations FROM (SELECT row_json FROM \
         (SELECT TO_JSON_STRING(c) AS row_json, 1 AS side FROM kumosql_current AS c \
         UNION ALL SELECT TO_JSON_STRING(p), -1 FROM kumosql_proposed AS p) \
         GROUP BY row_json HAVING SUM(side) != 0)"
    )
}
