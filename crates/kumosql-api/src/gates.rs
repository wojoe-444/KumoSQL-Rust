//! The one place a tripped gate becomes an exit status.
//!
//! A gate flag (`--fail-on ...`, `--fail-on-regression`, `--max-score-delta`) never changes the
//! document: the report is printed in full. A tripped gate then sets the exit status
//! [`crate::EXIT_GATE`] (3, apart from 2 for an input error) and writes one line per tripped gate
//! to stderr, `kumosql: gate NAME failed: WHAT`. Every command that has gates goes through
//! [`trip`], so the status and the line look the same everywhere.

use kumosql_analysis::baseline::GateResult;
use serde::Serialize;

use crate::{CliError, Envelope, Output, EXIT_GATE};

/// The stderr line of one tripped gate.
pub(crate) fn line(gate: &str, detail: &str) -> String {
    format!("kumosql: gate {gate} failed: {detail}")
}

/// Mark `output` as a gate failure for the given `(gate, detail)` pairs. Nothing changes when
/// the list is empty.
pub(crate) fn trip(mut output: Output, failures: &[(String, String)]) -> Output {
    if failures.is_empty() {
        return output;
    }
    output.exit_code = EXIT_GATE;
    output.stderr = Some(
        failures
            .iter()
            .map(|(gate, detail)| line(gate, detail))
            .collect::<Vec<_>>()
            .join("\n"),
    );
    output
}

/// The printed document, tripped by the failed ones of the gates it holds.
pub(crate) fn gated<T: Serialize>(
    result: Result<Envelope<T>, CliError>,
    gates: impl Fn(&T) -> &[GateResult],
    pretty: bool,
) -> Output {
    match result {
        Ok(document) => {
            let failed = failures(gates(&document.report));
            trip(Output::document(Ok(document), pretty), &failed)
        }
        Err(error) => Output::error(&error, pretty),
    }
}

/// A gate that passes when nothing was found. The message counts and names nothing: it is written
/// to stderr, and the report has the names.
pub(crate) fn count_gate(gate: &str, count: usize, what: &str) -> GateResult {
    zero_gate(gate, count, format!("{count} {what}"))
}

/// A gate that passes when `count` is 0, with its own message.
pub(crate) fn zero_gate(gate: &str, count: usize, message: String) -> GateResult {
    GateResult {
        gate: gate.into(),
        passed: count == 0,
        measured: count as f64,
        threshold: 0.0,
        offenders: Vec::new(),
        message,
    }
}

/// The failed gates of a list of results as `(gate, message)` pairs.
pub(crate) fn failures(results: &[GateResult]) -> Vec<(String, String)> {
    results
        .iter()
        .filter(|r| !r.passed)
        .map(|r| (r.gate.clone(), r.message.clone()))
        .collect()
}
