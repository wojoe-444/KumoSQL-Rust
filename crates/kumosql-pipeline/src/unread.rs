//! What a loaded project did not evaluate, and how far that reaches.
//!
//! An expression the loader leaves in the SQL can stand for any text, a `ref()` included, so the
//! action that holds it has unknown SQL and unknown reads, and so has everything read through it.
//! [`crate::Model::unread`] records it per action; [`Pipeline::unread_closure`] follows it
//! downstream. A compiled graph that lists an action supplies both, which clears it.

use std::collections::BTreeMap;

use crate::Pipeline;

impl Pipeline {
    /// One thing that was not evaluated and so may read any table, or `None` when the reads of
    /// every action are known.
    pub fn unknown_reads(&self) -> Option<String> {
        if let Some((key, model)) = self.models.iter().find(|(_, m)| !m.unread.is_empty()) {
            return Some(format!("{} in {key}", model.unread[0]));
        }
        if let Some(path) = self.unread_definitions.first() {
            return Some(format!("the actions {path} defines"));
        }
        self.unread_tables.values().next().cloned()
    }

    /// Every action that holds something not evaluated, or reads such an action (through any
    /// number of others), with why. `cleared` names actions whose own unevaluated parts the
    /// caller knows by other means; what they read is still followed.
    pub fn unread_closure(&self, cleared: &dyn Fn(&str) -> bool) -> BTreeMap<String, String> {
        let mut out: BTreeMap<String, String> = self
            .models
            .iter()
            .filter(|(key, model)| !model.unread.is_empty() && !cleared(key))
            .map(|(key, model)| {
                let why = format!("{} in {key} was not evaluated", model.unread.join(", "));
                (key.clone(), why)
            })
            .collect();
        let unlisted = self
            .unread_definitions
            .first()
            .map(|path| format!("the actions {path} defines could not be read"))
            .or_else(|| self.unread_tables.get("").cloned());
        if out.is_empty() && unlisted.is_none() && self.unread_tables.is_empty() {
            return out;
        }
        let table_reads = self.table_reads();
        let mut readers: BTreeMap<String, Vec<&String>> = BTreeMap::new();
        for (key, model) in &self.models {
            let reads = table_reads
                .get(key)
                .into_iter()
                .flatten()
                .cloned()
                .chain(model.dependencies.iter().map(|t| t.key()));
            for read in reads {
                let read = self.resolve(&read).unwrap_or(read);
                if read == *key {
                    continue;
                }
                let why = match self.unread_tables.get(&read) {
                    Some(why) => Some(why),
                    None => unlisted.as_ref().filter(|_| {
                        !self.models.contains_key(&read) && !self.sources.contains_key(&read)
                    }),
                };
                if let Some(why) = why {
                    out.entry(key.clone())
                        .or_insert_with(|| format!("it reads {read}, and {why}"));
                }
                readers.entry(read).or_default().push(key);
            }
        }
        let mut todo: Vec<(String, String)> = out.clone().into_iter().collect();
        while let Some((key, why)) = todo.pop() {
            for reader in readers.get(&key).into_iter().flatten() {
                if !out.contains_key(*reader) {
                    let via = if why.starts_with("it reads ") {
                        why.clone()
                    } else {
                        format!("it reads {key}: {why}")
                    };
                    out.insert((*reader).clone(), via.clone());
                    todo.push(((*reader).clone(), via));
                }
            }
        }
        out
    }
}
