//! Review records and the `x_upstream` block of accepted cases, decoded strictly and validated.
//!
//! A review record (`kumosql-upstream-review-1`) documents one bounded pass over one upstream: the
//! pinned revision range, how candidates were screened, and a decision for every shortlisted
//! candidate. An accepted candidate names a case file in the shared v1 pair format; its
//! `x_upstream` block carries the provenance. See docs/upstream-regression-intake.md.

use std::collections::{BTreeMap, BTreeSet};

use serde::Deserialize;
use serde_json::Value as Json;

pub const REVIEW_FORMAT: &str = "kumosql-upstream-review-1";

/// Licences whose text may be copied or adapted into this MIT repository with attribution.
/// Any other licence allows only a reference and an independently written case.
pub const COPYABLE_LICENCES: [&str; 5] =
    ["MIT", "Apache-2.0", "BSD-2-Clause", "BSD-3-Clause", "ISC"];

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Review {
    pub format: String,
    pub upstream: String,
    pub repository: String,
    pub license: String,
    pub reviewed_on: String,
    pub range: Range,
    pub selection: Selection,
    pub candidates: Vec<Candidate>,
    #[serde(default)]
    pub follow_ups: Vec<FollowUp>,
    pub summary: Summary,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Range {
    pub from_ref: String,
    pub from_commit: String,
    pub to_ref: String,
    pub to_commit: String,
    /// `git rev-list [--first-parent] --count from_commit..to_commit`.
    pub first_parent: bool,
    pub commits: usize,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Selection {
    /// The exact local command that lists the screened commits.
    pub command: String,
    pub screened: usize,
    /// How the screened subjects were cut down to the shortlist.
    pub shortlist_rule: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Classification {
    KumosqlDefect,
    UpstreamDefect,
    DialectDifference,
    Unsupported,
    Unresolved,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    Accepted,
    Excluded,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Exclusion {
    /// An existing test already holds the pair (`duplicate_of`, checked by the scan).
    Duplicate,
    /// No BigQuery spelling or behaviour to test.
    NoBigqueryEquivalent,
    /// Physical execution, storage, memory, statistics, crashes or runtime errors: nothing a
    /// result-level pair in the owner suite can observe.
    OutsideScope,
    /// Testable in principle, but KumoSQL cannot express the input or observation yet.
    Unsupported,
    /// The candidate would expose a held-out case, or its licence forbids the needed copy.
    Exposure,
    /// The intended result could not be established offline.
    Unresolved,
    /// The fix shows in parse acceptance, printing, name resolution, lineage, inferred types or
    /// an analysis error, not in two valid queries with different results. `covered_by` names
    /// the focused offline test that keeps it.
    NotAPair,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Candidate {
    pub id: String,
    pub title: String,
    pub commit: String,
    #[serde(default)]
    pub issue: Option<String>,
    #[serde(default)]
    pub fix: Option<String>,
    pub classification: Classification,
    pub decision: Decision,
    #[serde(default)]
    pub exclusion: Option<Exclusion>,
    /// Accepted: the case file, relative to the intake directory.
    #[serde(default)]
    pub case: Option<String>,
    /// Duplicate: the existing file, relative to the repository root.
    #[serde(default)]
    pub duplicate_of: Option<String>,
    /// A minimized pair written while screening. Required for a duplicate, so the scan can
    /// confirm it. Never a fixture.
    #[serde(default)]
    pub probe: Option<Probe>,
    /// The focused offline test that keeps an excluded candidate, relative to the repository
    /// root. Required for `not_a_pair`; the test checks the file names the candidate id.
    #[serde(default)]
    pub covered_by: Option<String>,
    pub reason: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Probe {
    pub left_sql: String,
    pub right_sql: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FollowUp {
    pub candidate: String,
    pub proposal: String,
    /// A KumoSQL issue once one is filed; `null` while it is only proposed.
    #[serde(default)]
    pub issue: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Summary {
    pub shortlisted: usize,
    pub accepted: usize,
    pub excluded: usize,
}

/// The `x_upstream` block of an accepted case.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Upstream {
    pub upstream: String,
    pub repository: String,
    pub license: String,
    /// `original` (upstream text unmodified), `adapted` (upstream text modified) or
    /// `independent` (written from the description; nothing copied).
    pub status: String,
    pub attribution: String,
    #[serde(default)]
    pub issue: Option<String>,
    #[serde(default)]
    pub fix: Option<String>,
    pub fix_commit: String,
    pub versions: Versions,
    pub dialect: String,
    pub classification: Classification,
    pub preconditions: String,
    pub expected_observation: String,
    pub evidence: String,
    pub owner_suite: String,
    #[serde(default)]
    pub related: Vec<String>,
    pub observed_at: String,
    /// Four-mode outcome class per mode at `observed_at`.
    pub observed: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Versions {
    pub affected: String,
    pub fixed: String,
}

pub fn is_commit(s: &str) -> bool {
    s.len() == 40
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn is_short_commit(s: &str) -> bool {
    (7..=40).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn is_date(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 10
        && b[4] == b'-'
        && b[7] == b'-'
        && b.iter()
            .enumerate()
            .all(|(i, c)| i == 4 || i == 7 || c.is_ascii_digit())
}

fn blank(s: &str) -> bool {
    s.trim().is_empty()
}

/// Every problem with one review on its own. Cross-file checks (case files, duplicates,
/// held-out exposure) live in the test.
pub fn review_problems(r: &Review) -> Vec<String> {
    let mut p = Vec::new();
    let at = |what: &str| format!("{}: {what}", r.upstream);
    if r.format != REVIEW_FORMAT {
        p.push(at(&format!(
            "format is {:?}, not {REVIEW_FORMAT}",
            r.format
        )));
    }
    if blank(&r.upstream)
        || !r
            .upstream
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        p.push(at("upstream must be a lower-case name"));
    }
    if !r.repository.starts_with("https://") {
        p.push(at("repository must be an https URL"));
    }
    if blank(&r.license) {
        p.push(at("license is empty"));
    }
    if !is_date(&r.reviewed_on) {
        p.push(at("reviewed_on must be YYYY-MM-DD"));
    }
    for (name, sha) in [
        ("range.from_commit", &r.range.from_commit),
        ("range.to_commit", &r.range.to_commit),
    ] {
        if !is_commit(sha) {
            p.push(at(&format!("{name} must be a full 40-digit commit")));
        }
    }
    if r.range.from_commit == r.range.to_commit || r.range.commits == 0 {
        p.push(at("the range is empty"));
    }
    if r.selection.screened > r.range.commits {
        p.push(at("more commits screened than the range holds"));
    }
    if blank(&r.selection.command) || blank(&r.selection.shortlist_rule) {
        p.push(at("selection needs its command and shortlist rule"));
    }
    if r.selection.screened < r.candidates.len() {
        p.push(at("more candidates than screened commits"));
    }
    let mut ids = BTreeSet::new();
    for c in &r.candidates {
        let at = |what: &str| format!("{}: {}: {what}", r.upstream, c.id);
        if !ids.insert(c.id.as_str()) {
            p.push(at("repeated candidate id"));
        }
        if !c.id.starts_with(&format!("{}-", r.upstream)) {
            p.push(at("candidate id must start with the upstream name"));
        }
        if blank(&c.title) || blank(&c.reason) {
            p.push(at("title and reason are required"));
        }
        if !is_commit(&c.commit) {
            p.push(at("commit must be a full 40-digit commit"));
        }
        for url in [&c.issue, &c.fix].into_iter().flatten() {
            if !url.starts_with(&r.repository) {
                p.push(at(&format!("{url} is not in {}", r.repository)));
            }
        }
        match c.decision {
            Decision::Accepted => {
                if c.case.is_none() {
                    p.push(at("an accepted candidate names its case file"));
                }
                if c.exclusion.is_some() || c.duplicate_of.is_some() || c.covered_by.is_some() {
                    p.push(at("an accepted candidate has no exclusion"));
                }
                if matches!(
                    c.classification,
                    Classification::Unsupported | Classification::Unresolved
                ) {
                    p.push(at(
                        "an unsupported or unresolved candidate cannot be accepted",
                    ));
                }
            }
            Decision::Excluded => {
                if c.case.is_some() {
                    p.push(at("an excluded candidate has no case file"));
                }
                match c.exclusion {
                    None => p.push(at("an excluded candidate records its exclusion")),
                    Some(Exclusion::Duplicate) => {
                        if c.duplicate_of.is_none() || c.probe.is_none() {
                            p.push(at("a duplicate names duplicate_of and its probe pair"));
                        }
                    }
                    Some(e) => {
                        if c.duplicate_of.is_some() {
                            p.push(at("duplicate_of belongs to a duplicate"));
                        }
                        if e == Exclusion::NotAPair && c.covered_by.is_none() {
                            p.push(at("not_a_pair names the focused test in covered_by"));
                        }
                    }
                }
            }
        }
    }
    for f in &r.follow_ups {
        if !ids.contains(f.candidate.as_str()) || blank(&f.proposal) {
            p.push(at(&format!(
                "follow-up for {} names no candidate or no proposal",
                f.candidate
            )));
        }
    }
    let accepted = r
        .candidates
        .iter()
        .filter(|c| c.decision == Decision::Accepted)
        .count();
    let summary = (accepted, r.candidates.len() - accepted, r.candidates.len());
    if (
        r.summary.accepted,
        r.summary.excluded,
        r.summary.shortlisted,
    ) != summary
    {
        p.push(at(&format!(
            "summary says {} accepted, {} excluded of {} shortlisted; the candidates give {}, {} of {}",
            r.summary.accepted,
            r.summary.excluded,
            r.summary.shortlisted,
            summary.0,
            summary.1,
            summary.2
        )));
    }
    p
}

/// Problems with an accepted case's `x_upstream` block against the candidate that accepted it.
pub fn upstream_problems(
    id: &str,
    raw: &Json,
    review: &Review,
    candidate: &Candidate,
) -> (Option<Upstream>, Vec<String>) {
    let mut p = Vec::new();
    let at = |what: &str| format!("{id}: {what}");
    let Some(block) = raw.get("x_upstream") else {
        return (None, vec![at("an intake case carries x_upstream")]);
    };
    let u: Upstream = match serde_json::from_value(block.clone()) {
        Ok(u) => u,
        Err(e) => return (None, vec![at(&format!("x_upstream: {e}"))]),
    };
    if u.upstream != review.upstream
        || u.repository != review.repository
        || u.license != review.license
    {
        p.push(at(
            "x_upstream names another upstream, repository or licence than its review",
        ));
    }
    if u.fix_commit != candidate.commit || u.issue != candidate.issue || u.fix != candidate.fix {
        p.push(at(
            "x_upstream and the candidate disagree on the issue, fix or commit",
        ));
    }
    if u.classification != candidate.classification {
        p.push(at(
            "x_upstream and the candidate disagree on the classification",
        ));
    }
    match u.status.as_str() {
        "independent" => {}
        "original" | "adapted" => {
            if !COPYABLE_LICENCES.contains(&u.license.as_str()) {
                p.push(at(&format!(
                    "{} text may not be copied under {}; keep the reference and write the case independently",
                    u.status, u.license
                )));
            }
        }
        other => p.push(at(&format!(
            "status {other:?} is not original, adapted or independent"
        ))),
    }
    let source = raw.pointer("/provenance/source").and_then(Json::as_str);
    if source != Some(u.status.as_str()) {
        p.push(at("provenance.source must equal x_upstream.status"));
    }
    for (name, text) in [
        ("attribution", &u.attribution),
        ("dialect", &u.dialect),
        ("preconditions", &u.preconditions),
        ("expected_observation", &u.expected_observation),
        ("evidence", &u.evidence),
        ("owner_suite", &u.owner_suite),
        ("versions.affected", &u.versions.affected),
        ("versions.fixed", &u.versions.fixed),
    ] {
        if blank(text) {
            p.push(at(&format!("{name} is empty")));
        }
    }
    if !is_short_commit(&u.observed_at) {
        p.push(at("observed_at must be a KumoSQL commit"));
    }
    let modes: Vec<&str> = u.observed.keys().map(String::as_str).collect();
    if modes != ["contracts", "project", "schema", "sql"] {
        p.push(at(
            "observed must give an outcome for each of the four modes",
        ));
    }
    (Some(u), p)
}
