//! Compare synthetic messages with the Lean model, including the internal
//! representation before evaluate_query returns a public failure.
use super::{guard, safe_wrap};
use crate::error::{rt, EvalFailure};
use crate::runtime::{CExpr, Ctx, Env};
use crate::{clean, datetime, EvalType, Value};

#[test]
#[ignore = "run with experiments/check_lean.py"]
fn replay_message_boundaries() {
    let ctx = Ctx::new(datetime::zone("UTC").unwrap(), None, 10);
    let env = Env {
        row: &[],
        outer: None,
        ctx: &ctx,
        ctes: None,
    };
    for msg in [
        "",
        "a",
        "\0",
        "\0\0",
        "\0arg",
        "\0arg\0",
        "\0arg\0\0arg\0tail",
        "\0\0arg\0",
        "x\0arg\0",
        "\0雪",
    ] {
        let mut expr = CExpr::from_fn(EvalType::Int64, move |_| Err(rt(msg)));
        for depth in 0..=6 {
            let EvalFailure::RuntimeError(raw) = expr.eval(&env).unwrap_err() else {
                panic!("expected a runtime error")
            };
            let public = clean(Err(EvalFailure::RuntimeError(raw.clone()))).unwrap_err();
            assert_eq!(public.message(), msg);
            let next = match safe_wrap(expr.clone()).eval(&env) {
                Err(EvalFailure::RuntimeError(m)) => format!("some {:?}", m.as_bytes()),
                Ok(Value::Null) => "none".to_owned(),
                _ => panic!("unexpected SAFE result"),
            };
            println!(
                "MARK example : inspect {depth} {:?} = ({:?}, {:?}, {next}) := by decide +kernel",
                msg.as_bytes(),
                raw.as_bytes(),
                public.message().as_bytes()
            );
            expr = guard(expr);
        }
    }
}
