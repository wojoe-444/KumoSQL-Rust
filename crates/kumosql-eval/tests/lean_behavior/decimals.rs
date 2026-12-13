//! Compare decimal results in scaled units, without going through FLOAT64.
use kumosql_eval::{evaluate, BigNumeric, Database, EvalOptions, EvalType, Numeric, Table, Value};
use num_bigint::BigInt;
use num_traits::ToPrimitive;

#[derive(Clone, Copy)]
struct Kind {
    lean: &'static str,
    sql: &'static str,
    scale: u32,
}

impl Kind {
    fn ty(self) -> EvalType {
        if self.sql == "NUMERIC" {
            EvalType::Numeric
        } else {
            EvalType::BigNumeric
        }
    }

    fn cell(self, x: &BigInt) -> Value {
        if self.sql == "NUMERIC" {
            Value::Numeric(Numeric::from_scaled(x.to_i128().unwrap()).unwrap())
        } else {
            Value::BigNumeric(BigNumeric::from_scaled(x.clone()).unwrap())
        }
    }

    // The plain SQL and literal SQLX ref must agree on type, value and failure class.
    fn run(self, expr: &str, table: &Table) -> String {
        let db = Database::with_tables([("t", table.clone())]);
        let execute = |source: &str| {
            let query = format!("SELECT {expr} FROM {source}");
            match evaluate(&query, &db, &EvalOptions::default()) {
                Ok(result) => {
                    assert!(result.deterministic);
                    assert_eq!(result.columns[0].1, self.ty());
                    assert_eq!(result.rows.len(), 1);
                    match result.rows[0].as_slice() {
                        [Value::Numeric(n)] => format!(".value ({})", n.scaled()),
                        [Value::BigNumeric(n)] => format!(".value ({})", n.scaled()),
                        [Value::Null] => ".null".into(),
                        _ => panic!("unexpected decimal value"),
                    }
                }
                Err(e) if e.is_runtime_error() => ".runtime".into(),
                Err(e) if e.is_unsupported() => ".unsupported".into(),
                Err(_) => panic!("synthetic decimal analysis failure"),
            }
        };
        let value = execute("t");
        assert_eq!(value, execute(r#"${ref("t")}"#));
        value
    }

    fn emit(self, expr: &str, table: &Table, func: &str, args: &str) -> String {
        let result = self.run(expr, table);
        println!(
            "LEAN example : DecimalSQL.{func} {} {args} = {result} := by decide +kernel",
            self.lean
        );
        result
    }

    fn binary(self, a: &BigInt, b: &BigInt) {
        let table = Table::new(
            vec![("x".into(), self.ty()), ("y".into(), self.ty())],
            vec![vec![self.cell(a), self.cell(b)]],
        );
        for (op, symbol, safe) in [
            ("add", "+", "SAFE_ADD"),
            ("sub", "-", "SAFE_SUBTRACT"),
            ("mul", "*", "SAFE_MULTIPLY"),
            ("div", "/", "SAFE_DIVIDE"),
        ] {
            let result = self.emit(
                &format!("x {symbol} y"),
                &table,
                "arithmetic",
                &format!(".{op} ({a}) ({b})"),
            );
            if self.ty() == EvalType::Numeric {
                let wrapped = self.run(&format!("{safe}(x,y)"), &table);
                assert_eq!(
                    wrapped,
                    if result == ".runtime" {
                        ".null"
                    } else {
                        &result
                    }
                );
            }
        }
    }

    fn rounding(self, x: &BigInt, digits: i64) {
        let table = Table::new(vec![("x".into(), self.ty())], vec![vec![self.cell(x)]]);
        for (mode, expr) in [
            ("away", format!("ROUND(x,{digits})")),
            ("even", format!("ROUND(x,{digits},'ROUND_HALF_EVEN')")),
            ("trunc", format!("TRUNC(x,{digits})")),
        ] {
            self.emit(&expr, &table, "round", &format!(".{mode} ({x}) ({digits})"));
        }
        if digits == 0 {
            for mode in ["ceil", "floor"] {
                self.emit(
                    &format!("{mode}(x)"),
                    &table,
                    "round",
                    &format!(".{mode} ({x}) 0"),
                );
            }
        }
    }

    fn aggregate(self, rows: &[Option<&BigInt>]) {
        let values = rows
            .iter()
            .map(|x| vec![x.map_or(Value::Null, |v| self.cell(v))])
            .collect();
        let table = Table::new(vec![("x".into(), self.ty())], values);
        let args = rows
            .iter()
            .map(|x| x.map_or_else(|| "none".into(), |v| format!("some ({v})")))
            .collect::<Vec<_>>()
            .join(", ");
        for (expr, avg) in [("SUM(x)", false), ("AVG(x)", true)] {
            self.emit(expr, &table, "aggregate", &format!("{avg} [{args}]"));
        }
    }

    fn text(self, digits: &str, exponent: i64, negative: bool) {
        let sign = if negative { "-" } else { "" };
        let text = format!("{sign}{digits}e{exponent}");
        let table = Table::new(
            vec![("x".into(), EvalType::String)],
            vec![vec![Value::String(text)]],
        );
        let frac = digits.split_once('.').map_or(0, |(_, f)| f.len());
        let all = digits.replace('.', "");
        let n = all.trim_start_matches('0');
        let shift = i128::from(exponent) + i128::from(self.scale) - frac as i128;
        let args = format!(
            "{negative} {} {} ({shift})",
            if n.is_empty() { "0" } else { n },
            n.len()
        );
        self.emit(
            &format!("CAST(x AS {})", self.sql),
            &table,
            "textValue",
            &args,
        );
    }
}

#[test]
#[ignore = "run with experiments/check_lean.py"]
fn decimal_semantics() {
    for kind in [
        Kind {
            lean: ".num",
            sql: "NUMERIC",
            scale: 9,
        },
        Kind {
            lean: ".big",
            sql: "BIGNUMERIC",
            scale: 38,
        },
    ] {
        let unit = BigInt::from(10u8).pow(kind.scale);
        let limit = if kind.ty() == EvalType::Numeric {
            BigInt::from(10u8).pow(38)
        } else {
            BigInt::from(1u8) << 255usize
        };
        let max = &limit - 1u8;
        let min = if kind.ty() == EvalType::Numeric {
            -&max
        } else {
            -&limit
        };
        let half = &unit / 2u8;
        let one = BigInt::from(1u8);
        for (a, b) in [
            (&unit, &BigInt::from(0)),
            (&one, &half),
            (&-&one, &half),
            (&unit, &(&unit * -3)),
            (&max, &unit),
            (&min, &-&unit),
            (&min, &one),
            (&max, &max),
            (&max, &one),
            (&min, &max),
            (
                &BigInt::from(33_922_749_158_348_355_422_663_814_614_872_973i128),
                &BigInt::from(99_690),
            ),
        ] {
            kind.binary(a, b);
        }
        for (x, d) in [
            (&half, 0),
            (&-&half, 0),
            (&(&half * 5), 0),
            (&(&half * -3), 0),
            (&max, 0),
            (&min, 0),
            (&-&unit, -29),
            (&max, -29),
            (&min, -39),
            (&max, -120),
            (&one, i64::MAX),
            (&one, kind.scale as i64 - 1),
        ] {
            kind.rounding(x, d);
        }
        for xs in [
            &[][..],
            &[None],
            &[Some(&one), None, Some(&unit)],
            &[Some(&max), Some(&one)],
            &[Some(&min), Some(&-&one)],
            &[Some(&max), Some(&max)],
            &[Some(&max), Some(&one), Some(&-&one)],
            &[Some(&max), Some(&-&one), Some(&one)],
            &[Some(&min), Some(&max)],
        ] {
            kind.aggregate(xs);
        }
        let cut = -i64::from(kind.scale) - 1;
        for (digits, exp, sign) in [
            ("1", i64::MAX, false),
            ("1.1", i64::MIN, true),
            ("0", i64::MAX, false),
            ("4.9999", cut, false),
            ("5", cut, true),
            ("5.01", cut, false),
            ("12345", cut, true),
            ("1.234", 2, true),
            ("1", 29, false),
            ("1", 39, false),
        ] {
            kind.text(digits, exp, sign);
        }
    }
}
