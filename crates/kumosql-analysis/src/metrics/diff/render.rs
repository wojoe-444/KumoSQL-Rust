//! A Markdown table of a metric diff, for pull requests and reports.

use super::types::*;
use super::{readable, short_model};
use crate::metrics::definition::SourceLocation;

fn cell(text: &str) -> String {
    text.replace('|', "\\|").replace(['\r', '\n'], " ")
}

fn side_cell(side: &Option<DifferenceSide>) -> String {
    let Some(side) = side else {
        return "-".into();
    };
    let mut text = format!("`{}`", cell(&readable(&side.fragment)).replace('`', "'"));
    if let Some(SourceLocation { file, line }) = &side.location {
        text.push_str(&format!(" ({file}:{line})"));
    }
    if let Some(model) = &side.origin_model {
        text.push_str(&format!(" in `{}`", short_model(model)));
    }
    text
}

fn relation_name(relation: PredicateRelation) -> &'static str {
    match relation {
        PredicateRelation::Subset => "subset",
        PredicateRelation::Superset => "superset",
        PredicateRelation::Overlapping => "overlapping",
        PredicateRelation::Disjoint => "disjoint",
        PredicateRelation::Unknown => "unknown",
    }
}

fn rows(out: &mut String, differences: &[MetricDifference], prefix: &str) {
    for d in differences {
        let mut kind = format!("{prefix}{}", d.kind.name());
        if let Some(relation) = d.relation {
            kind.push_str(&format!(" ({})", relation_name(relation)));
        }
        out.push_str(&format!(
            "| {} | {} | {} | {} | {} |\n",
            kind,
            d.severity.name(),
            side_cell(&d.left),
            side_cell(&d.right),
            cell(&d.explanation)
        ));
        let nested_prefix = match d.kind {
            DifferenceKind::RatioNumerator => "numerator > ",
            DifferenceKind::RatioDenominator => "denominator > ",
            _ => "",
        };
        rows(out, &d.nested, &format!("{prefix}{nested_prefix}"));
    }
}

/// The diff as Markdown: a heading, then a table with one row per difference (`kind | severity
/// | A | B | explanation`, each side with file and line). Differences inside a ratio's
/// numerator or denominator follow their parent row, prefixed with `numerator >` or
/// `denominator >`.
pub fn render_markdown(diff: &MetricDiff) -> String {
    let mut out = format!(
        "### Metric diff: `{}.{}` (A) vs `{}.{}` (B)\n\n",
        short_model(&diff.left.model),
        diff.left.column,
        short_model(&diff.right.model),
        diff.right.column
    );
    if diff.differences.is_empty() {
        if diff.equal_definitions {
            out.push_str(
                "No differences: the definitions are equal. This compares definitions, not data; it does not prove the values are equal.\n",
            );
        } else {
            out.push_str(
                "No differences found, but a part could not be read, so the definitions are not shown equal.\n",
            );
        }
        return out;
    }
    out.push_str("| Kind | Severity | A | B | Explanation |\n");
    out.push_str("| --- | --- | --- | --- | --- |\n");
    rows(&mut out, &diff.differences, "");
    out
}
