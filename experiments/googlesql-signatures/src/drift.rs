//! A semantic diff between two generated tables: what a refresh changes in behaviour, without
//! the input hashes and sizes that change with every upstream commit.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Debug;

use crate::model::{Function, Table};

/// Keyed comparison of two lists: added, removed and changed entries, one line each.
fn keyed<T: Debug + PartialEq, K: Ord + Debug>(
    what: &str,
    old: &[T],
    new: &[T],
    key: impl Fn(&T) -> K,
    out: &mut Vec<String>,
) {
    let old: BTreeMap<K, &T> = old.iter().map(|x| (key(x), x)).collect();
    let new: BTreeMap<K, &T> = new.iter().map(|x| (key(x), x)).collect();
    for (k, o) in &old {
        match new.get(k) {
            None => out.push(format!("- {what} removed: {o:?}")),
            Some(n) if n != o => out.push(format!("- {what} changed: {o:?} -> {n:?}")),
            Some(_) => {}
        }
    }
    for (k, n) in &new {
        if !old.contains_key(k) {
            out.push(format!("- {what} added: {n:?}"));
        }
    }
}

fn function(old: &Function, new: &Function, out: &mut Vec<String>) {
    let name = &new.name;
    if old.alias != new.alias
        || old.arguments_are_coercible != new.arguments_are_coercible
        || old.mode != new.mode
    {
        out.push(format!(
            "- {name}: options changed: alias {:?} -> {:?}, coercible {} -> {}, mode {:?} -> {:?}",
            old.alias,
            new.alias,
            old.arguments_are_coercible,
            new.arguments_are_coercible,
            old.mode,
            new.mode
        ));
    }
    keyed(
        &format!("{name} signature"),
        &old.signatures,
        &new.signatures,
        |s| s.id.clone(),
        out,
    );
    let ids = |f: &Function| {
        f.signatures
            .iter()
            .map(|s| s.id.clone())
            .collect::<Vec<_>>()
    };
    let (o, n) = (ids(old), ids(new));
    if o != n && o.iter().collect::<BTreeSet<_>>() == n.iter().collect::<BTreeSet<_>>() {
        // Order decides ties between equally close signatures.
        out.push(format!("- {name}: signature order changed: {o:?} -> {n:?}"));
    }
    lines(
        &format!("{name} code hook"),
        &old.code_hooks,
        &new.code_hooks,
        out,
    );
    lines(
        &format!("{name} dropped signature"),
        &old.dropped,
        &new.dropped,
        out,
    );
}

fn lines(what: &str, old: &[String], new: &[String], out: &mut Vec<String>) {
    let o: BTreeSet<&String> = old.iter().collect();
    let n: BTreeSet<&String> = new.iter().collect();
    for x in o.difference(&n) {
        out.push(format!("- {what} removed: {x}"));
    }
    for x in n.difference(&o) {
        out.push(format!("- {what} added: {x}"));
    }
}

/// Every behavioural difference from `old` to `new`, in a stable order. Empty when a refresh
/// changes only input hashes.
pub fn semantic_diff(old: &Table, new: &Table) -> Vec<String> {
    let mut out = Vec::new();
    if old.generator != new.generator {
        out.push(format!(
            "- generator: {:?} -> {:?}",
            old.generator, new.generator
        ));
    }
    keyed(
        "type kind",
        &old.type_kinds,
        &new.type_kinds,
        |t| t.kind.clone(),
        &mut out,
    );
    keyed(
        "type support",
        &old.type_support,
        &new.type_support,
        |t| t.kind.clone(),
        &mut out,
    );
    keyed(
        "cast",
        &old.casts,
        &new.casts,
        |c| (c.from.clone(), c.to.clone()),
        &mut out,
    );
    let old_fns: BTreeMap<&str, &Function> =
        old.functions.iter().map(|f| (f.name.as_str(), f)).collect();
    for f in &new.functions {
        match old_fns.get(f.name.as_str()) {
            None => out.push(format!("- function added: {}", f.name)),
            Some(o) => function(o, f, &mut out),
        }
    }
    for f in &old.functions {
        if !new.functions.iter().any(|n| n.name == f.name) {
            out.push(format!("- function removed: {}", f.name));
        }
    }
    let supers = |t: &Table| {
        t.derived
            .supertypes
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect::<Vec<_>>()
    };
    keyed(
        "derived supertypes",
        &supers(old),
        &supers(new),
        |(k, _)| k.clone(),
        &mut out,
    );
    lines(
        "not represented",
        &old.not_represented,
        &new.not_represented,
        &mut out,
    );
    out
}

/// The diff as Markdown, with both sources named.
pub fn markdown(old: &Table, new: &Table) -> String {
    let name = |t: &Table| {
        format!(
            "{} ({})",
            t.source.release.as_deref().unwrap_or("unreleased"),
            t.source.commit
        )
    };
    let changed_inputs = old
        .source
        .inputs
        .iter()
        .zip(&new.source.inputs)
        .filter(|(o, n)| o != n)
        .count();
    let diff = semantic_diff(old, new);
    let mut s = format!(
        "# Semantic drift: {} to {}\n\nWritten by `cargo run -- diff`. {} of {} inputs differ in bytes; {} behavioural changes:\n\n",
        name(old),
        name(new),
        changed_inputs,
        new.source.inputs.len(),
        diff.len()
    );
    for line in &diff {
        s.push_str(line);
        s.push('\n');
    }
    s
}
