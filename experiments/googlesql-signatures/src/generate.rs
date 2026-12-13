//! Builds the table from verified inputs and writes it deterministically.

use std::collections::BTreeMap;
use std::path::Path;

use crate::extract::{self, strip_comments, Source as CppSource, Vocabulary};
use crate::model::{Derived, Generator, Source, Table, GENERATOR_VERSION};
use crate::pin::{self, Pin, PinFile};

const TYPE_CC: &str = "googlesql/public/types/type.cc";
const SIMPLE_TYPE_CC: &str = "googlesql/public/types/simple_type.cc";
const CAST_CC: &str = "googlesql/public/cast.cc";
const INTERNAL_1: &str = "googlesql/common/builtin_function_internal_1.cc";
const SIGNATURE_FILES: [&str; 3] = [
    "googlesql/common/builtin_function_internal_2.cc",
    "googlesql/common/builtin_function_internal_3.cc",
    "googlesql/common/builtin_function_array.cc",
];

/// Generates the table for `pin` from a checkout (any directory holding the pinned files).
pub fn generate_from_checkout(pins: &PinFile, pin: &Pin, checkout: &Path) -> Result<Table, String> {
    let inputs = pin::read_inputs(pin, checkout)?;
    generate(pins, pin, &inputs)
}

/// Generates the table from `(path, text)` inputs. Pure: the same inputs give the same table.
pub fn generate(pins: &PinFile, pin: &Pin, inputs: &[(String, String)]) -> Result<Table, String> {
    let get = |path: &str| -> Result<&str, String> {
        inputs
            .iter()
            .find(|(p, _)| p == path)
            .map(|(_, t)| t.as_str())
            .ok_or_else(|| format!("input {path} missing from the pin"))
    };
    let mut notes = Vec::new();
    let type_kinds = extract::type_kinds(get(TYPE_CC)?).map_err(|e| format!("{TYPE_CC}: {e}"))?;
    let type_support = extract::type_support(get(SIMPLE_TYPE_CC)?)
        .map_err(|e| format!("{SIMPLE_TYPE_CC}: {e}"))?;
    let casts = extract::casts(get(CAST_CC)?, &type_kinds, &mut notes)
        .map_err(|e| format!("{CAST_CC}: {e}"))?;

    let internal_1 = strip_comments(get(INTERNAL_1)?);
    let sources: Vec<CppSource> = SIGNATURE_FILES
        .iter()
        .map(|p| {
            Ok(CppSource {
                path: p.to_string(),
                text: strip_comments(get(p)?),
            })
        })
        .collect::<Result<_, String>>()?;
    let vocabulary = Vocabulary::read(&sources, &internal_1)?;
    let functions = extract::functions(&sources, &vocabulary, &pins.functions, &mut notes)?;
    for f in &functions {
        for hook in &f.code_hooks {
            notes.push(format!(
                "{}: {hook} runs C++ code before or after matching; not applied",
                f.name
            ));
        }
        for d in &f.dropped {
            notes.push(format!("{}: signature dropped, {d}", f.name));
        }
    }
    notes.push(
        "coercer.cc: signature matching, cost ranking, templated-type inference and supertype selection are code; the resolver re-implements them by hand"
            .to_string(),
    );

    let specificity: BTreeMap<&str, i32> = type_kinds
        .iter()
        .map(|k| (k.kind.as_str(), k.specificity))
        .collect();
    let simple: BTreeMap<&str, bool> = type_kinds
        .iter()
        .map(|k| (k.kind.as_str(), k.simple))
        .collect();
    let mut supertypes: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for c in &casts {
        if c.from == c.to
            || !c.cast.implicit()
            || !simple.get(c.from.as_str()).copied().unwrap_or(false)
            || !simple.get(c.to.as_str()).copied().unwrap_or(false)
            || c.to == "VARIANT"
        {
            continue;
        }
        supertypes
            .entry(c.from.clone())
            .or_default()
            .push(c.to.clone());
    }
    for list in supertypes.values_mut() {
        list.sort_by_key(|k| specificity[k.as_str()]);
    }

    Ok(Table {
        generator: Generator {
            name: "googlesql-signatures-study".to_string(),
            version: GENERATOR_VERSION,
        },
        source: Source {
            repository: pins.repository.clone(),
            release: pin.release.clone(),
            commit: pin.commit.clone(),
            licence: pins.licence.clone(),
            inputs: pin.files.clone(),
        },
        type_kinds,
        type_support,
        casts,
        functions,
        derived: Derived { supertypes },
        not_represented: notes,
    })
}

/// The committed byte form: pretty JSON, LF line ends, one trailing newline.
pub fn to_bytes(table: &Table) -> Vec<u8> {
    let mut s = serde_json::to_string_pretty(table).expect("serializable");
    s.push('\n');
    s.into_bytes()
}

pub fn from_bytes(bytes: &[u8]) -> Result<Table, String> {
    serde_json::from_slice(bytes).map_err(|e| format!("generated table: {e}"))
}
