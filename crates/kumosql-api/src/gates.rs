//! The one place a tripped gate becomes an exit status.
//!
//! A gate flag (`--fail-on ...`, `--fail-on-regression`, `--max-score-delta`) never changes the
//! document: the report is printed in full. A tripped gate then sets the exit status
//! [`crate::EXIT_GATE`] (3, apart from 2 for an input error) and writes one line per tripped gate
//! to stderr, `kumosql: gate NAME failed: WHAT`. Every command that has gates goes through
//! [`trip`], so the status and the line look the same everywhere.

use kumosql_analysis::baseline::GateResult;

use crate::{Output, EXIT_GATE};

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

/// The failed gates of a list of results as `(gate, message)` pairs.
pub(crate) fn failures(results: &[GateResult]) -> Vec<(String, String)> {
    results
        .iter()
        .filter(|r| !r.passed)
        .map(|r| (r.gate.clone(), r.message.clone()))
        .collect()
}
