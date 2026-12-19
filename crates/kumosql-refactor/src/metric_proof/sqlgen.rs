//! The read-only SQL of a metric proof: a metric's value per grain key, two such sides compared
//! side by side, and the checks every emitted string passes. Nothing here runs a query.

use kumosql_prover::util::{quote_ident, quote_path};
use kumosql_prover::{NumericTolerance, SnapshotPin};

use super::grain::Roll;
use super::types::GapSql;

/// One metric's keys and value as the SQL names them.
pub(crate) struct SideSelect {
    /// `(source column, name in the SQL)` of each shared key, in order.
    pub keys: Vec<(String, String)>,
    pub value: String,
}

/// `SELECT <keys> AS key_i, <value> AS value FROM <from>`; with `roll`, the values are brought up
/// to the keys (the source has finer keys that are not selected).
pub(crate) fn metric_select(from: &str, side: &SideSelect, roll: Option<Roll>) -> String {
    let mut items: Vec<String> = side
        .keys
        .iter()
        .map(|(column, name)| format!("{} AS {}", quote_ident(column), name))
        .collect();
    items.push(format!("{} AS value", quote_ident(&side.value)));
    let inner = format!("SELECT {} FROM {from}", items.join(", "));
    match roll {
        None => inner,
        Some(roll) => {
            let names: Vec<&str> = side.keys.iter().map(|(_, n)| n.as_str()).collect();
            let mut outer: Vec<String> = names.iter().map(|n| n.to_string()).collect();
            outer.push(format!("{} AS value", roll.sql("value")));
            let group = if names.is_empty() {
                String::new()
            } else {
                format!(" GROUP BY {}", names.join(", "))
            };
            format!(
                "SELECT {} FROM ({inner}) AS kumo_fine{group}",
                outer.join(", ")
            )
        }
    }
}

/// A table of the warehouse as SQL.
pub(crate) fn table(key: &str) -> String {
    quote_path(key)
}

/// Add `FOR SYSTEM_TIME AS OF` to every base-table read of `select` when a pin is given.
pub(crate) fn pinned(select: &str, pin: Option<&SnapshotPin>) -> Result<String, String> {
    match pin {
        None => Ok(select.to_string()),
        Some(pin) => pin
            .pin_query(select)
            .map(|p| p.sql)
            .map_err(|e| e.to_string()),
    }
}

fn names(keys: usize) -> Vec<String> {
    (0..keys).map(super::grain::key_name).collect()
}

/// The CTE of one side: its keys and value, a join text for every key (equal for equal keys, a
/// NULL key equal to a NULL key) and a marker that the row exists.
fn side_cte(name: &str, select: &str, keys: usize) -> String {
    let mut extra: Vec<String> = names(keys)
        .iter()
        .enumerate()
        .map(|(i, k)| format!("TO_JSON_STRING(s.{k}) AS kumo_join_{}", i + 1))
        .collect();
    extra.push("TRUE AS kumo_present".into());
    format!(
        "{name} AS (SELECT s.*, {} FROM ({select}) AS s)",
        extra.join(", ")
    )
}

/// The two CTEs that compare the sides `left` and `right` (CTE names) key by key: `{name}_join`
/// (a `FULL OUTER JOIN` on the keys) and `{name}` with the differences and the verdict per key.
fn comparison_ctes(
    name: &str,
    left: &str,
    right: &str,
    keys: usize,
    tol: Option<&NumericTolerance>,
) -> String {
    let key_names = names(keys);
    let mut select: Vec<String> = key_names
        .iter()
        .map(|k| format!("COALESCE(l.{k}, r.{k}) AS {k}"))
        .collect();
    select.extend([
        "l.value AS left_value".to_string(),
        "r.value AS right_value".to_string(),
        "l.kumo_present IS NOT NULL AS in_left".to_string(),
        "r.kumo_present IS NOT NULL AS in_right".to_string(),
    ]);
    let join = if keys == 0 {
        format!("{left} AS l CROSS JOIN {right} AS r")
    } else {
        let on: Vec<String> = (1..=keys)
            .map(|i| format!("l.kumo_join_{i} = r.kumo_join_{i}"))
            .collect();
        format!(
            "{left} AS l FULL OUTER JOIN {right} AS r ON {}",
            on.join(" AND ")
        )
    };
    let mut differs = vec![
        "WHEN NOT in_left OR NOT in_right THEN TRUE".to_string(),
        "WHEN left_value IS NULL OR right_value IS NULL THEN (left_value IS NULL) != (right_value IS NULL)".to_string(),
        "WHEN left_value = right_value THEN FALSE".to_string(),
        "WHEN IS_NAN(left_number) AND IS_NAN(right_number) THEN FALSE".to_string(),
    ];
    if let Some(tol) = tol {
        differs.push(format!(
            "WHEN left_number IS NOT NULL AND right_number IS NOT NULL AND NOT IS_INF(left_number) AND NOT IS_INF(right_number) THEN NOT ({})",
            tol.bound("left_number", "right_number")
        ));
    }
    differs.push("ELSE TRUE".into());
    format!(
        "{name}_join AS (SELECT {} FROM {join}), {name} AS (SELECT n.*, ABS(n.left_number - n.right_number) AS absolute_difference, SAFE_DIVIDE(ABS(n.left_number - n.right_number), GREATEST(ABS(n.left_number), ABS(n.right_number))) AS relative_difference, CASE {} END AS differs FROM (SELECT j.*, SAFE_CAST(j.left_value AS FLOAT64) AS left_number, SAFE_CAST(j.right_value AS FLOAT64) AS right_number FROM {name}_join AS j) AS n)",
        select.join(", "),
        differs.join(" ")
    )
}

/// One row about every key compared in `compared`.
fn summary_select(compared: &str) -> String {
    format!(
        "SELECT COUNT(*) AS keys_compared, COUNTIF(in_left AND in_right) AS keys_in_both, COUNTIF(in_left AND NOT in_right) AS keys_left_only, COUNTIF(in_right AND NOT in_left) AS keys_right_only, COUNTIF(differs) AS keys_that_differ, SAFE_DIVIDE(COUNTIF(differs), COUNT(*)) AS share_of_keys_that_differ, MAX(absolute_difference) AS max_absolute_difference, SUM(absolute_difference) AS sum_absolute_difference FROM {compared}"
    )
}

/// The keys of `compared` that differ, the largest absolute difference first.
fn top_select(compared: &str, keys: usize, top: usize) -> String {
    let mut items = names(keys);
    items.extend(
        [
            "left_value",
            "right_value",
            "left_number - right_number AS difference",
            "absolute_difference",
            "relative_difference",
            "in_left",
            "in_right",
        ]
        .map(String::from),
    );
    let mut order = vec![
        "COALESCE(absolute_difference, ABS(COALESCE(left_number, right_number))) DESC NULLS LAST"
            .to_string(),
    ];
    if keys > 0 {
        order.push(format!(
            "TO_JSON_STRING(STRUCT({}))",
            names(keys).join(", ")
        ));
    }
    format!(
        "SELECT {} FROM {compared} WHERE differs ORDER BY {} LIMIT {top}",
        items.join(", "),
        order.join(", ")
    )
}

/// The gap over two sides: `left` and `right` are the sides' selects (already pinned).
pub(crate) fn gap(
    left: &str,
    right: &str,
    keys: usize,
    tol: Option<&NumericTolerance>,
    top: usize,
    notes: Vec<String>,
) -> GapSql {
    let with = format!(
        "WITH {}, {}, {}",
        side_cte("kumo_left", left, keys),
        side_cte("kumo_right", right, keys),
        comparison_ctes("kumo_gap", "kumo_left", "kumo_right", keys, tol)
    );
    GapSql {
        summary: format!("{with} {}", summary_select("kumo_gap")),
        top_keys: format!(
            "{with} {}",
            top_select("kumo_gap", keys, top.clamp(1, super::types::MAX_TOP))
        ),
        notes,
    }
}

/// An attribution query: the unchanged comparison of `left` with `right`, and the comparison of
/// the adjusted side with the other side, as two rows of the gap summary. `adjusted_is_left`
/// says which side the adjusted select replaces.
pub(crate) fn attribution(
    left: &str,
    right: &str,
    adjusted: &str,
    adjusted_is_left: bool,
    keys: usize,
    tol: Option<&NumericTolerance>,
    label: &str,
) -> String {
    let (adj_l, adj_r) = if adjusted_is_left {
        ("kumo_adjusted", "kumo_right")
    } else {
        ("kumo_left", "kumo_adjusted")
    };
    format!(
        "WITH {}, {}, {}, {}, {} SELECT 'baseline' AS scenario, s.* FROM ({}) AS s UNION ALL SELECT '{label}' AS scenario, s.* FROM ({}) AS s",
        side_cte("kumo_left", left, keys),
        side_cte("kumo_right", right, keys),
        side_cte("kumo_adjusted", adjusted, keys),
        comparison_ctes("kumo_base", "kumo_left", "kumo_right", keys, tol),
        comparison_ctes("kumo_changed", adj_l, adj_r, keys, tol),
        summary_select("kumo_base"),
        summary_select("kumo_changed"),
    )
}

/// Whether `sql` is one read-only query under both validators of the workspace.
pub(crate) fn check_read_only(sql: &str) -> Result<(), String> {
    kumosql_bq::sql_validation::validate_readonly_query(sql).map_err(|e| e.to_string())?;
    kumosql_sql::validate_readonly_query(sql).map_err(|e| e.to_string())?;
    Ok(())
}
