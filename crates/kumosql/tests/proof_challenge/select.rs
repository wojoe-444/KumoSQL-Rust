//! Selecting successful proofs to challenge.
//!
//! Two feeds, both offline:
//!
//! * the four-mode harness (docs/four-mode-harness.md): every case of the smoke set and the
//!   shared corpus runs in every mode through the harness's own adapters (`modes::run` with the
//!   public prover), is scored by the harness (`score::classify`, `score::attribute`), and every
//!   run whose status is `proven` is selected, whatever its expected label or credit;
//! * targeted rules (`targets.rs`): hand-written pairs aimed at one rule or premise each.
//!
//! Selection retains the mode, the proof path (`proof_method`), the schema the prover received,
//! the scope and the exact premise texts, and tags identity pairs so they are counted apart.

use std::collections::BTreeMap;

use crate::challenge::Candidate;
use crate::format::{self, Mode};
use crate::modes::{run, PublicProver};
use crate::score::{attribute, classify};

/// What the four-mode feed held before selection, per mode.
#[derive(Debug, Default, Clone)]
pub struct Feed {
    pub candidates: Vec<Candidate>,
    /// mode -> (runs, proven runs, unsupported runs)
    pub per_mode: BTreeMap<&'static str, (usize, usize, usize)>,
}

pub fn four_mode() -> Feed {
    let cases = format::load_all().unwrap_or_else(|problems| panic!("{}", problems.join("\n")));
    let mut runs = Vec::new();
    let mut records = Vec::new();
    for case in &cases {
        for mode in Mode::ALL {
            let r = run(&PublicProver, case, mode);
            records.push(classify(case, mode, &r));
            runs.push((case, mode, r));
        }
    }
    attribute(&mut records);
    let mut feed = Feed::default();
    for ((case, mode, r), record) in runs.into_iter().zip(&records) {
        let entry = feed.per_mode.entry(mode.name()).or_default();
        entry.0 += 1;
        let (Ok(input), Some(result)) = (r.input, r.result) else {
            entry.2 += 1;
            continue;
        };
        if !result.proven() {
            continue;
        }
        entry.1 += 1;
        let tables = case
            .schema
            .iter()
            .map(|(t, cols)| {
                (
                    t.clone(),
                    cols.iter().map(|(c, ty)| (c.clone(), ty.clone())).collect(),
                )
            })
            .collect();
        feed.candidates.push(Candidate {
            id: case.id.clone(),
            origin: case.origin,
            family: case.family.clone(),
            mode: mode.name(),
            left_sql: input.left_sql,
            right_sql: input.right_sql,
            tables,
            schema: input.schema,
            ordered: false,
            compare_names: true,
            same_tie_breaking: false,
            discharged: case.discharged.clone(),
            proof: result,
            identity: case.identity,
            evidence_mode: record
                .evidence_mode
                .map(|e| e.name().to_string())
                .unwrap_or_else(|| "none".into()),
            analyst_outcome: record.analyst_outcome.to_string(),
        });
    }
    feed
}
