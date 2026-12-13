//! Opt-in script observations for experiments/check_lean.py. Only token
//! classes, offsets, flags and per-input procedure IDs enter the output.
use super::*;
use crate::{decode_sqlx_bytes, mask_sqlx, split_sqlx_sections};
use std::path::Path;
use std::process::Command;

fn boundaries(parts: &[(&str, &str)]) {
    // Start at a nonzero token offset, including when the suffix is empty.
    let input = parts.iter().map(|p| p.0).collect::<Vec<_>>().join(" ");
    let text = format!("SELECT 0; {input}");
    let mut s = Splitter {
        text: &text,
        toks: lex(&text),
        i: 3,
    };
    let base = s.i;
    assert_eq!(s.n(), base + parts.len());
    let mut header = |keyword: &str| {
        s.i = base;
        let (start, end) = s.scan_through(&[keyword]);
        assert_eq!(start, base);
        assert!(end <= s.i && s.i <= s.n());
        (end - base, s.i - base)
    };
    let then = header("THEN");
    let until = header("END");
    let mut statement = |inside| {
        s.i = base;
        let node = s.simple(inside);
        assert!(s.i <= s.n());
        let len = node.map_or(0, |n| s.toks[base..].partition_point(|t| t.end <= n.end));
        (len, s.i - base)
    };
    let outside = statement(false);
    let inside = statement(true);
    let ts = parts.iter().map(|p| p.1).collect::<Vec<_>>().join(", ");
    println!("CUT example : inspect [{ts}] = ({then:?}, {until:?}, {outside:?}, {inside:?}) := by decide +kernel");
}

fn cuts() {
    let atom = ("'THEN; END'", ".atom");
    let left = ("(", ".lparen");
    let right = (")", ".rparen");
    let case = ("CASE", ".caseWord");
    let end = ("END", ".endWord");
    let then = ("THEN", ".keyword");
    let semi = (";", ".semi");
    let alphabet = [atom, left, right, case, end, then, semi];
    boundaries(&[]);
    for x in alphabet {
        boundaries(&[x]);
        for y in alphabet {
            boundaries(&[x, y]);
            for z in alphabet {
                boundaries(&[x, y, z]);
            }
        }
    }
    boundaries(&[left, case, then, end, right, then, atom]);
    boundaries(&[case, case, end, then, end, then]);
    boundaries(&[case, left, semi, right, end, end]);
    boundaries(&[atom, left, end, right, end, semi]);
}

fn scalars(text: &str) -> Vec<u32> {
    text.chars().map(u32::from).collect()
}

fn values() {
    for (style, q) in [
        ("single", "'"),
        ("double", "\""),
        ("tripleSingle", "'''"),
        ("tripleDouble", "\"\"\""),
    ] {
        for (prefix, raw, bytes) in [
            ("", false, false),
            ("R", true, false),
            ("b", false, true),
            ("br", true, true),
        ] {
            for body in [
                "",
                "é",
                "λ中",
                "🙂",
                "x\ny",
                "x\ry",
                "x\\",
                "\\n\\t\\r",
                "\\?",
                "\\\x60",
                "\\\\",
                "\\'",
                "\\\"",
                "\\x20",
                "\\🙂",
            ] {
                for end in ["", q] {
                    let suffix = format!("{body}{end}");
                    let token = format!("{prefix}{q}{suffix}");
                    let actual = match string_value(&token) {
                        None => "none".to_owned(),
                        Some(value) => format!("some {:?}", scalars(&value)),
                    };
                    println!("VALUE example : ScriptString.value .{style} {raw} {bytes} {:?} = {actual} := by decide +kernel", scalars(&suffix));
                }
            }
        }
    }
}

fn name_id(names: &mut Vec<String>, name: &str) -> usize {
    if let Some(i) = names.iter().position(|n| n == name) {
        return i;
    }
    names.push(name.to_owned());
    names.len() - 1
}

fn forest(nodes: &[ScriptNode], names: &mut Vec<String>) -> String {
    let mut trees = Vec::new();
    for node in nodes {
        let kind = match node.kind {
            NodeKind::Stmt => {
                trees.push(format!("(.stmt {} {})", node.start, node.end));
                continue;
            }
            NodeKind::Begin => ".beginBlock".into(),
            NodeKind::Procedure => format!("(.procedure {})", name_id(names, &node.name)),
            NodeKind::If => ".ifBlock".into(),
            NodeKind::While => ".whileLoop".into(),
            NodeKind::Loop => ".loop".into(),
            NodeKind::For => ".forLoop".into(),
            NodeKind::Repeat => ".repeatLoop".into(),
            NodeKind::Case => ".caseBlock".into(),
        };
        for (i, branch) in node.branches.iter().enumerate() {
            let body = forest(branch, names);
            trees.push(format!("(.branch {kind} {i} {body})"));
        }
    }
    trees
        .into_iter()
        .rev()
        .fold(".empty".into(), |rest, t| format!("(.seq {t} {rest})"))
}

fn observe(tag: &str, text: &str) {
    let mut names = vec![String::new()];
    let tree = forest(&script_tree(text), &mut names);
    let breaks: Vec<_> = text
        .bytes()
        .enumerate()
        .filter_map(|(i, b)| (b == b'\n').then_some(i))
        .collect();
    let mut rows = Vec::new();
    let mut prev = 0;
    for stmt in split_script(text) {
        let (a, b) = (stmt.span.start, stmt.span.end);
        assert!(prev <= a && a < b);
        assert!(text.get(a..b) == Some(stmt.text.as_str()));
        prev = b;
        let id = name_id(&mut names, &stmt.in_procedure);
        rows.push(format!(
            "⟨({a},{b}),{},{},{id}⟩",
            stmt.line, stmt.conditional
        ));
    }
    println!(
        "{tag} example : ScriptWalk.split {breaks:?} {tree} = [{}] := by decide +kernel",
        rows.join(", ")
    );
}

fn synthetic() {
    let bodies = [
        "BEGIN SELECT 1; EXCEPTION WHEN ERROR THEN SELECT 2; END;",
        "IF (x) THEN SELECT 1; ELSEIF y THEN SELECT 2; ELSE SELECT 3; END IF;",
        "WHILE x DO SELECT 1; END WHILE;",
        "lbl: LOOP SELECT 1; END LOOP lbl;",
        "FOR r IN (SELECT 1) DO SELECT r; END FOR;",
        "REPEAT SELECT 1; UNTIL x END REPEAT;",
        "CASE x WHEN 1 THEN SELECT 1; ELSE SELECT 2; END CASE;",
        "CREATE PROCEDURE q() BEGIN SELECT 1; EXCEPTION WHEN ERROR THEN SELECT 2; END;",
    ];
    for (body, count) in bodies.into_iter().zip([2, 3, 1, 1, 1, 1, 2, 2]) {
        for (before, after) in [
            ("", ""),
            ("IF ready THEN", "END IF;"),
            ("BEGIN SELECT 0; EXCEPTION WHEN ERROR THEN", "END;"),
            ("CREATE PROCEDURE p() BEGIN", "END;"),
            (
                "CREATE PROCEDURE p() BEGIN EXCEPTION WHEN ERROR THEN",
                "END;",
            ),
        ] {
            let text = format!("SELECT 'λ;';\r\n{before}\n{body}\n{after}\nSELECT 9");
            // Independent of the script_tree input to Lean, check that the
            // intended bodies really were recognized by the block parser.
            let stmts = split_script(&text);
            let first = 1 + usize::from(before.contains("SELECT 0"));
            assert_eq!(stmts.len(), first + count + 1);
            assert_eq!(stmts[0].text, "SELECT 'λ;'");
            assert_eq!(stmts[first + count].text, "SELECT 9");
            let owner = if before.starts_with("CREATE") {
                "p"
            } else if body.starts_with("CREATE") {
                "q"
            } else {
                ""
            };
            for stmt in &stmts[first..first + count] {
                assert_eq!(stmt.line, 3);
                assert_eq!(stmt.in_procedure, owner);
                assert!(stmt.text.starts_with("SELECT "));
            }
            observe("TREE", &text);
        }
    }
    for text in [
        "",
        ";;; -- ;",
        "BEGIN SELECT CASE WHEN x THEN 1 END END;",
        "SELECT '''a;\nb''', `x;y`; /* ; */ SELECT 2;",
        "BEGIN TRANSACTION; SELECT 1; COMMIT TRANSACTION;",
        "IF x",
        "IF x THEN SELECT 1; ELSEIF y",
        "WHILE x",
        "CASE x WHEN y",
        "BEGIN SELECT 1; EXCEPTION WHEN ERROR",
        "FOR r IN (SELECT 1)",
        "CREATE PROCEDURE p() BEGIN EXCEPTION WHEN ERROR",
    ] {
        observe("TREE", text);
    }
}

#[test]
#[ignore = "run with experiments/check_lean.py"]
fn replay_scripts() {
    cuts();
    values();
    synthetic();
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let files = Command::new("git")
        .current_dir(&root)
        .args(["ls-files", "-z", "--", "*.sql", "*.sqlx"])
        .output()
        .unwrap();
    assert!(files.status.success());
    let mut expected = 0;
    for name in files.stdout.split(|&b| b == 0).filter(|s| !s.is_empty()) {
        let path = root.join(std::str::from_utf8(name).unwrap());
        assert!(path.is_file() && !path.is_symlink());
        let sql = decode_sqlx_bytes(&std::fs::read(path).unwrap());
        observe("FILETREE", &sql);
        if !name.ends_with(b".sqlx") {
            continue;
        }
        let Ok(sections) = split_sqlx_sections(&sql) else {
            assert!(name.ends_with(b"/broken.sqlx"));
            continue;
        };
        expected += sections.iter().filter(|s| !s.is_block()).count();
        for section in sections.into_iter().filter(|s| !s.is_block()) {
            let masked = mask_sqlx(&section.text).unwrap();
            observe("MASKTREE", &masked.masked);
        }
    }
    println!("SCRIPT_SECTIONS {expected}");
}
