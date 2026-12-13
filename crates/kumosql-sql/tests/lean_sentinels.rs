//! Positional SQLX tokens in flattened SQL, with controlled literal gaps.
use kumosql_sql::restore_sqlx;
use kumosql_sql::sqlx::{mask_sqlx_with_spans, restore_sqlx_after_rewrite};

fn compare(parts: &[(&str, &str)], tail: &str) {
    let mut sql = String::new();
    let mut edits = Vec::new();
    let mut ranges = Vec::new();
    for &(gap, original) in parts {
        sql.push_str(gap);
        let opening = sql.len();
        sql.push_str(original);
        ranges.push(opening..sql.len());
        edits.push(format!("({:?},{:?})", gap.as_bytes(), original.as_bytes()));
    }
    sql.push_str(tail);

    let (masked, map) = mask_sqlx_with_spans(&sql).unwrap();
    assert_eq!(masked.restorations.len(), parts.len());
    let mut ordinals = Vec::new();
    for (item, range) in masked.restorations.iter().zip(ranges) {
        assert_eq!(item.span.start..item.span.end, range);
        assert_eq!(item.original, sql[range.clone()]);
        assert!(!item.whole);
        let ordinal: usize = item
            .token
            .strip_prefix("__sqlx_token_")
            .unwrap()
            .strip_suffix("__")
            .unwrap()
            .parse()
            .unwrap();
        ordinals.push(ordinal);
        let pos = masked.masked.find(&item.token).unwrap();
        let end = pos + item.token.len();
        for i in pos..end {
            assert_eq!(map.original_offset(i), range.start);
        }
        assert_eq!(map.original_offset(end), range.end);
        let lost = masked.masked.replacen(&item.token, "", 1);
        let twice = format!("{}{}", masked.masked, item.token);
        assert!(restore_sqlx(&masked, &lost).is_err());
        assert!(restore_sqlx(&masked, &twice).is_err());
    }
    let restored = restore_sqlx(&masked, &masked.masked).unwrap();
    assert_eq!(restored, sql);
    assert_eq!(
        restore_sqlx_after_rewrite(&masked, &masked.masked).unwrap(),
        sql
    );
    println!(
        "SENTINEL example : inspectMask [{}] {:?} = ({ordinals:?}, {:?}, some {:?}) := by decide +kernel",
        edits.join(","),
        tail.as_bytes(),
        masked.masked.as_bytes(),
        restored.as_bytes()
    );
}

#[test]
#[ignore = "run with experiments/check_lean.py"]
fn flat_restore() {
    // The first or second neighboring token can close the partial spelling.
    for n in [0, 1, 2] {
        for left in ["", "_", "__"] {
            for right in ["", "_", "__"] {
                let gap = format!("{left}sqlx_token_{n:03}{right}");
                compare(&[("SELECT '", "${x}"), (&gap, "${y}"), ("", "${x}")], "'");
                let before = format!("SELECT 'é{gap}");
                compare(&[(&before, "${x}"), ("", "${y}")], "水'");
                let after = format!("{gap}'");
                compare(&[("SELECT '", "${x}"), ("", "${y}")], &after);
            }
        }
    }
    compare(&[], "-- ${inert}");
    compare(&[("", "${x}"), ("", "${x}")], "");
    compare(&[("SELECT ", "${ref('sqlx_token_000')}")], "");
    compare(&[("SELECT `", "${x}")], "`");
    compare(&[("/* sqlx_token_001 */", "${x}"), ("", "${y}")], "");
    compare(
        &[("sqlx_token_0000", "${x}"), ("sqlx_token_001", "${z}")],
        "",
    );
}

#[test]
#[ignore = "run with experiments/check_lean.py"]
fn rewritten_masks() {
    for original in ["${x}", "${ref('t')}"] {
        let (masked, _) = mask_sqlx_with_spans(original).unwrap();
        let token = &masked.restorations[0].token;
        for rewritten in [
            "SELECT 1".to_owned(),
            format!("é + {token}"),
            format!("{token}{token}"),
            format!("{token}{}", &token[1..]),
            format!("{token}{}", &token[2..]),
            format!("{token}, {token}"),
        ] {
            let result = match restore_sqlx(&masked, &rewritten) {
                Ok(s) => format!("some {:?}", s.as_bytes()),
                Err(_) => "none".to_owned(),
            };
            println!(
                "REWRITTEN example : undo {0:?} {0:?} [({1:?}, {2:?})] = {result} := by decide +kernel",
                rewritten.as_bytes(),
                token.as_bytes(),
                original.as_bytes()
            );
        }
    }
}
