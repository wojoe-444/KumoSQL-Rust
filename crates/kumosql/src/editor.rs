//! Request-scoped controls and reusable, local analysis for editor buffers.
//! Results contain no permission to apply a rewrite.
use crate::{Kumo, Lineage, QueryError};
use kumosql_pipeline::SchemaFile;
use kumosql_sql::{parse_query, Span, SqlError};
use std::collections::VecDeque;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::Instant;

/// Share a token between a worker and its caller. Cancellation is one-way.
#[derive(Clone, Default)]
pub struct Cancellation(Arc<AtomicBool>);

impl Cancellation {
    pub fn cancel(&self) {
        self.0.store(true, Ordering::Release);
    }
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

/// Limits apply to each input, with one absolute deadline shared by the batch.
#[derive(Clone)]
pub struct Budget {
    pub max_bytes: usize,
    pub deadline: Option<Instant>,
    pub cancellation: Cancellation,
}

impl Default for Budget {
    fn default() -> Self {
        Self {
            max_bytes: 1_048_576,
            deadline: None,
            cancellation: Cancellation::default(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stop {
    Cancelled,
    Deadline,
    TooLarge,
    TraceTimeout,
}

impl Budget {
    fn check(&self, len: usize) -> Result<(), Stop> {
        if self.cancellation.is_cancelled() {
            return Err(Stop::Cancelled);
        }
        if self.deadline.is_some_and(|t| Instant::now() >= t) {
            return Err(Stop::Deadline);
        }
        if len > self.max_bytes {
            return Err(Stop::TooLarge);
        }
        Ok(())
    }
}

/// Half-open UTF-8 byte offsets into the original text. Recheck the document revision
/// before applying a suggestion. A syntax repair is never a verified rewrite.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Edit {
    pub range: Span,
    pub replacement: &'static str,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Diagnostic {
    pub code: &'static str,
    /// Absent when the SQLX scanner cannot give an exact position.
    pub span: Option<Span>,
    pub suggestion: Option<Edit>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Inspection {
    /// No lineage is guessed for syntactically incomplete input.
    pub lineage: Option<Lineage>,
    pub diagnostics: Vec<Diagnostic>,
}

impl Inspection {
    pub fn complete(&self) -> bool {
        self.lineage.is_some() && self.diagnostics.is_empty()
    }
}

pub type Outcome = Result<Arc<Inspection>, Stop>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Start,
    Parsed,
    Analyzed,
    Cached,
}

/// Owns at most `capacity` completed buffers. Zero disables caching.
/// The cache retains SQL and analysis in process memory until eviction or clear.
pub struct Editor {
    engine: Kumo,
    capacity: usize,
    cache: VecDeque<(String, Arc<Inspection>)>,
}

impl Editor {
    pub fn new(engine: Kumo, capacity: usize) -> Self {
        Self {
            engine,
            capacity,
            cache: VecDeque::new(),
        }
    }

    pub fn clear(&mut self) {
        self.cache.clear();
    }

    /// Load a schema snapshot from a host function. A failed refresh removes the old
    /// context so subsequent requests cannot accidentally consult stale evidence.
    pub fn refresh_schema<E>(
        &mut self,
        provider: impl FnOnce() -> Result<SchemaFile, E>,
    ) -> Result<(), E> {
        self.clear();
        self.engine = Kumo::new();
        self.engine = Kumo::new().with_schema(provider()?);
        Ok(())
    }

    pub fn inspect(&mut self, text: &str, budget: &Budget) -> Outcome {
        self.inspect_with(text, budget, |_| {})
    }

    /// Cooperative cancellation. An individual parser or lineage call runs to its
    /// next checkpoint. A late result never enters the cache.
    pub fn inspect_with(
        &mut self,
        text: &str,
        budget: &Budget,
        mut progress: impl FnMut(Phase),
    ) -> Outcome {
        let mut checkpoint = |phase| {
            progress(phase);
            budget.check(text.len())
        };
        budget.check(text.len())?;
        checkpoint(Phase::Start)?;
        if let Some((_, result)) = self.cache.iter().find(|(key, _)| key == text) {
            checkpoint(Phase::Cached)?;
            return Ok(Arc::clone(result));
        }

        // The parser maps token errors back across SQLX blocks and interpolations.
        // Keep its structured span, never the source-bearing error string.
        let parsed = parse_query(text).map(|_| ());
        checkpoint(Phase::Parsed)?;
        let report = match parsed {
            Err(error) => invalid(text, error),
            Ok(()) => match self.engine.query(text) {
                Err(QueryError::TimedOut) => return Err(Stop::TraceTimeout),
                Err(_) => Inspection {
                    lineage: None,
                    diagnostics: vec![Diagnostic {
                        code: "unavailable",
                        span: None,
                        suggestion: None,
                    }],
                },
                Ok(query) => {
                    let lineage = query.lineage().clone();
                    let partial = !query.unresolved_sqlx().is_empty()
                        || lineage.opaque.is_some()
                        || !lineage.unresolved.is_empty()
                        || !lineage.star_tables.is_empty()
                        || lineage.columns.iter().any(|c| c.unknown.is_some());
                    Inspection {
                        lineage: Some(lineage),
                        diagnostics: partial
                            .then_some(Diagnostic {
                                code: "incomplete_lineage",
                                span: None,
                                suggestion: None,
                            })
                            .into_iter()
                            .collect(),
                    }
                }
            },
        };
        checkpoint(Phase::Analyzed)?;
        let result = Arc::new(report);
        if self.capacity != 0 {
            if self.cache.len() == self.capacity {
                self.cache.pop_front();
            }
            self.cache.push_back((text.to_owned(), Arc::clone(&result)));
        }
        Ok(result)
    }

    pub fn batch<'a>(
        &mut self,
        inputs: impl IntoIterator<Item = &'a str>,
        budget: &Budget,
    ) -> Vec<Outcome> {
        inputs
            .into_iter()
            .map(|text| self.inspect(text, budget))
            .collect()
    }
}

fn invalid(text: &str, error: SqlError) -> Inspection {
    let span = error.span().filter(|s| text.get(s.start..s.end).is_some());
    let code = match error {
        SqlError::Lex { .. } => "lex_error",
        SqlError::Parse { .. } => "parse_error",
        _ => "sqlx_error",
    };
    let suggestion = if code == "parse_error" && parse_query(&format!("{text})")).is_ok() {
        Some(Edit {
            range: Span::new(text.len(), text.len()),
            replacement: ")",
        })
    } else {
        None
    };
    Inspection {
        lineage: None,
        diagnostics: vec![Diagnostic {
            code,
            span,
            suggestion,
        }],
    }
}
