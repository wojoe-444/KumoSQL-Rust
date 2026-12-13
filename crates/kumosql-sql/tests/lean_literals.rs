//! Opt-in bridge from actual printer spellings and lexer results to Lean.
//! Only numeric code points from synthetic inputs enter the generated file.
use kumosql_sql::{
    expr_to_sql, mask_sqlx, parse_expr, printer::ident_to_sql, restore_sqlx, token::QuoteStyle,
    tokenize, BytesLiteral, Expr, Ident, Literal, StringLiteral, TokenKind,
};

const STYLES: [(QuoteStyle, &str); 4] = [
    (QuoteStyle::Single, "single"),
    (QuoteStyle::Double, "double"),
    (QuoteStyle::TripleSingle, "tripleSingle"),
    (QuoteStyle::TripleDouble, "tripleDouble"),
];

fn points(s: &str) -> Vec<u32> {
    s.chars().map(u32::from).collect()
}

fn report(style: &str, raw: bool, values: &[u32], sql: &str) {
    let actual = points(sql);
    // All openers in the synthetic corpus have complete, simple JS bodies.
    let masked = mask_sqlx(sql).expect("valid interpolation");
    let count = masked.restorations.len();
    assert_eq!(restore_sqlx(&masked, &masked.masked).unwrap(), sql);
    // A following SQL comment must be outside the literal. In particular
    // an escaped quote cannot make this marker an active template.
    let followed = format!("{sql} -- ${{ignored}}\n${{active}}");
    let next = mask_sqlx(&followed).unwrap();
    assert_eq!(next.restorations.len(), count + 1);
    assert_eq!(next.restorations[count].original, "${active}");
    println!(
        "LITERAL example : (spelling .{style} {raw} {values:?}, openers {actual:?}, \
        LiteralReader.read {actual:?}) = ({actual:?}, {count}, some ({values:?}, [])) \
        := by decide +kernel"
    );
}

fn expression(expr: &Expr) -> String {
    let sql = expr_to_sql(expr);
    // The lexer must stop at the actual closing delimiter, even when the
    // body ends in protected quotes, a backslash run or a control character.
    let tokens = tokenize(&format!("{sql};")).expect("printed expression");
    assert_eq!(tokens.len(), 2);
    assert_eq!(tokens[0].text, sql);
    assert_eq!(tokens[0].span.start, 0);
    assert_eq!(tokens[0].span.end, sql.len());
    assert_eq!(tokens[1].text, ";");
    assert_eq!(&parse_expr(&sql).unwrap(), expr);
    sql
}

fn string(value: &str, raw: bool, quote: QuoteStyle) -> String {
    expression(&Expr::Literal(Literal::String(StringLiteral {
        value: value.into(),
        raw,
        quote,
    })))
}

fn identifier(value: &str) -> String {
    let sql = ident_to_sql(&Ident::quoted(value));
    let tokens = tokenize(&format!("{sql};")).unwrap();
    assert_eq!(tokens.len(), 2);
    assert_eq!(tokens[0].kind, TokenKind::QuotedIdentifier(value.into()));
    assert_eq!(tokens[0].text, sql);
    assert_eq!(tokens[1].text, ";");
    sql
}

fn bytes(value: &[u8]) {
    let sql = expression(&Expr::Literal(Literal::Bytes(BytesLiteral {
        value: value.into(),
        raw: true,
        quote: QuoteStyle::TripleDouble,
    })));
    let values: Vec<_> = value.iter().copied().map(u32::from).collect();
    report("bytes", false, &values, &sql);
}

fn text(value: &str, test_raw: bool) {
    let values = points(value);
    for (quote, style) in STYLES {
        let sql = string(value, false, quote);
        report(style, false, &values, &sql);
        if test_raw {
            let raw = string(value, true, quote);
            report(style, true, &values, &raw);
        }
    }
    report("ident", false, &values, &identifier(value));
}

#[test]
#[ignore = "run with experiments/check_lean.py"]
fn replay_literals() {
    let ascii: String = (0..=127u8).map(char::from).collect();
    for chunk in ascii.as_bytes().chunks(16) {
        text(std::str::from_utf8(chunk).unwrap(), false);
    }
    for chunk in (0..=255u8).collect::<Vec<_>>().chunks(16) {
        bytes(chunk);
    }
    for value in [
        "",
        "'",
        "\"",
        "'''",
        "\"\"\"",
        "a'b\"c",
        "\\",
        "\\\\",
        "\\\\\\",
        "a\\'b",
        "a\\\"b",
        "\n\r\t",
        "\0\u{7f}",
        "é水🦀",
        "\\🦀'",
        "'\"`\\",
        "/*x*/--\n#",
        "${a}",
        "\\${a}",
        "${a}${b}",
        "${a}''${b}",
        "a\nconfig {x:1}\nb",
    ] {
        text(value, true);
    }
    bytes(b"${a}\\${b}");
}

// The other side of Quoted.nonascii_text. Exercise every non-ASCII
// Unicode scalar, in batches so memory use stays independent of the range.
#[test]
#[ignore = "run with experiments/check_lean.py"]
fn unicode_passthrough() {
    let mut count = 0;
    for start in (128..=0x10ffffu32).step_by(4096) {
        let value: String = (start..start + 4096).filter_map(char::from_u32).collect();
        count += value.chars().count();
        for (quote, _) in STYLES {
            let delimiter = quote.delimiter();
            for raw in [false, true] {
                let sql = string(&value, raw, quote);
                let tag = if raw { "r" } else { "" };
                assert!(sql == format!("{tag}{delimiter}{value}{delimiter}"));
            }
        }
        assert!(identifier(&value) == format!("`{value}`"));
    }
    assert_eq!(count, 0x110000 - 0x800 - 128);
    println!("SCALARS {count}");
}
