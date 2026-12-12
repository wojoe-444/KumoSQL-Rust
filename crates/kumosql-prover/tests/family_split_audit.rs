//! Offline pre-score audit (#161). From the workspace root:
//! `cargo test --offline --locked -j 2 -p kumosql-prover --test family_split_audit`
//!
//! Synthetic grammar only: SELECT a.c FROM t AS a CROSS JOIN u AS b WHERE b.d op literal.
//! Either reference can bind to either source. ASCII letters for names (exact case),
//! ASCII whitespace, case-insensitive keywords, `=`, `<`, `>` and unsigned decimal digits
//! or single-line single-quoted strings without escapes. No nested scopes, comments,
//! schema checks or semantic rewrites. Unsupported shapes stop the audit.
//! Aliases must be distinct even when ignoring case. Two partitions, three split
//! fixtures, five duplicate variants, eight distinct controls and five rejected
//! queries. Family IDs are trusted; other related pairs
//! may escape detection. Finite success proves neither independence nor equivalence.
//! Splitting a public corpus does not make any part of it hidden.

#[derive(Clone, Copy)]
struct Case<'a> {
    family: &'a str,
    pair: [&'a str; 2],
}

#[derive(Eq, Ord, PartialEq, PartialOrd)]
struct Shape<'a> {
    tables: [&'a str; 2],
    projection: (usize, &'a str),
    predicate: (usize, &'a str),
    operator: char,
    literal: &'a str,
}

fn shape(sql: &str) -> Option<Shape<'_>> {
    let (prefix, tail) = sql.split_at(sql.find(['=', '<', '>'])?);
    let literal = tail[1..].trim_ascii();
    let quoted = literal
        .strip_prefix('\'')
        .and_then(|text| text.strip_suffix('\''));
    if !(quoted.is_some_and(|text| !text.contains(['\'', '\\', '\n', '\r']))
        || !literal.is_empty() && literal.bytes().all(|byte| byte.is_ascii_digit()))
    {
        return None;
    }
    let (head, rest) = prefix.split_once('.')?;
    let (sources, field) = rest.split_once('.')?;
    let field = field.trim_ascii();
    let [select, projected]: [&str; 2] = head
        .split_ascii_whitespace()
        .collect::<Vec<_>>()
        .try_into()
        .ok()?;
    let tokens: Vec<_> = sources.split_ascii_whitespace().collect();
    let &[column, from, left, as_left, first, cross, join, right, as_right, second, where_kw, filtered] =
        tokens.as_slice()
    else {
        return None;
    };
    if first.eq_ignore_ascii_case(second)
        || [column, left, first, right, second, field]
            .iter()
            .any(|name| name.is_empty() || !name.bytes().all(|byte| byte.is_ascii_alphabetic()))
        || [select, from, as_left, cross, join, as_right, where_kw]
            .iter()
            .zip(["SELECT", "FROM", "AS", "CROSS", "JOIN", "AS", "WHERE"])
            .any(|(actual, expected)| !actual.eq_ignore_ascii_case(expected))
    {
        return None;
    }
    let bind = |name: &str| [first, second].iter().position(|&alias| alias == name);
    Some(Shape {
        tables: [left, right],
        projection: (bind(projected)?, column),
        predicate: (bind(filtered)?, field),
        operator: tail.chars().next()?,
        literal,
    })
}

#[derive(Debug, PartialEq, Eq)]
enum Finding {
    Invalid(usize),
    Family(usize, usize),
    Pair(usize, usize),
}

fn audit(rows: &[(Case<'_>, usize)]) -> Result<(), Finding> {
    let mut seen = Vec::new();
    for (index, (case, partition)) in rows.iter().enumerate() {
        if case.family.trim().is_empty() {
            return Err(Finding::Invalid(index));
        }
        let [left, right] = case.pair.map(shape);
        let mut key = [
            left.ok_or(Finding::Invalid(index))?,
            right.ok_or(Finding::Invalid(index))?,
        ];
        key.sort();
        for (prior, (family, pair, split)) in seen.iter().enumerate() {
            if partition != split {
                if case.family == *family {
                    return Err(Finding::Family(prior, index));
                }
                if key == *pair {
                    return Err(Finding::Pair(prior, index));
                }
            }
        }
        seen.push((case.family, key, *partition));
    }
    Ok(())
}

const LEFT: &str = "SELECT a.id FROM t AS a CROSS JOIN u AS b WHERE b.tag = 'a.id  X'";
const RIGHT: &str = "SELECT a.id FROM t AS a CROSS JOIN u AS b WHERE b.tag = 1";
const BASE: Case = Case {
    family: "alpha",
    pair: [LEFT, RIGHT],
};

#[test]
fn detects_cross_partition_variants_even_with_different_ids() {
    let formatted = "select\na . id from t as a cross join u as b where b.tag='a.id  X'";
    let renamed = "SELECT b.id FROM t AS b CROSS JOIN u AS a WHERE a.tag = 'a.id  X'";
    for pair in [
        [RIGHT, LEFT],
        [formatted, RIGHT],
        [renamed, RIGHT],
        [RIGHT, renamed],
        [
            "select x.id from t as x cross join u as y where y.tag=1",
            renamed,
        ],
    ] {
        let variant = Case {
            family: "beta",
            pair,
        };
        assert_eq!(audit(&[(BASE, 0), (variant, 1)]), Err(Finding::Pair(0, 1)));
        assert_eq!(audit(&[(BASE, 0), (variant, 0)]), Ok(()));
    }
}

#[test]
fn shared_endpoint_alone_does_not_match() {
    for query in [
        LEFT.replace("  X", " X"),
        LEFT.replace("  X", "  x"),
        LEFT.replace("'a.id", "'b.id"),
        LEFT.replace("a.id FROM", "b.id FROM"),
        LEFT.replace("b.tag", "a.tag"),
        LEFT.replace('=', ">"),
        LEFT.replace("FROM t", "FROM v"),
    ] {
        let other = Case {
            family: "beta",
            pair: [&query, RIGHT],
        };
        assert_eq!(audit(&[(BASE, 0), (other, 1)]), Ok(()));
    }
    let two = RIGHT.replace('1', "2");
    let other = Case {
        family: "beta",
        pair: [LEFT, &two],
    };
    assert_eq!(audit(&[(BASE, 0), (other, 1)]), Ok(()));
}

#[test]
fn rejects_unresolved_or_unsupported_inputs() {
    for query in [
        LEFT.replace("b.tag", "c.tag"),
        LEFT.replace("AS b", "AS a"),
        LEFT.replace("AS b", "AS A").replace("b.tag", "A.tag"),
        LEFT.replace('=', "!="),
        LEFT.replace("X'", "X"),
    ] {
        let invalid = Case {
            pair: [RIGHT, &query],
            ..BASE
        };
        assert_eq!(audit(&[(invalid, 0)]), Err(Finding::Invalid(0)));
    }
}

#[test]
fn sorted_family_rank_keeps_siblings_together_regardless_of_input_order() {
    let sibling = Case {
        pair: [RIGHT, RIGHT],
        ..BASE
    };
    let other = Case {
        family: "beta",
        pair: [LEFT, LEFT],
    };
    assert_eq!(
        audit(&[(BASE, 0), (other, 1), (sibling, 1)]),
        Err(Finding::Family(0, 2))
    );
    for cases in [[BASE, other, sibling], [other, sibling, BASE]] {
        let mut families = cases.map(|case| case.family).to_vec();
        families.sort_unstable();
        families.dedup();
        let rows = cases.map(|case| (case, families.binary_search(&case.family).unwrap() % 2));
        for (case, split) in rows {
            assert_eq!(split, usize::from(case.family == "beta"));
        }
        assert_eq!(audit(&rows), Ok(()));
    }
}
