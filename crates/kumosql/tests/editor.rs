use kumosql::editor::{Budget, Editor, Phase, Stop};
use kumosql::{pipeline::SchemaFile, sql::parse_query, Kumo};
use std::sync::Arc;
use std::time::Instant;

#[test]
fn edits_keep_utf8_positions_and_parse_again() {
    let mut editor = Editor::new(Kumo::new(), 2);
    let b = Budget::default();
    for text in [
        "SELECT '雪😀', )",
        "config { type: \"view\" }\r\nSELECT '雪' FROM ${ref(\"orders\")} WHERE )",
    ] {
        let result = editor.inspect(text, &b).unwrap();
        assert!(!result.complete());
        let diagnostic = &result.diagnostics[0];
        let span = diagnostic.span.unwrap();
        assert_eq!(&text[span.start..span.end], ")");
        assert_eq!(diagnostic.code, "parse_error");
        assert!(diagnostic.suggestion.is_none());
    }
    for text in ["SELECT (1", "config { type: \"view\" }\nSELECT ('雪😀'"] {
        let result = editor.inspect(text, &b).unwrap();
        let diagnostic = &result.diagnostics[0];
        let edit = diagnostic.suggestion.as_ref().unwrap();
        assert!(edit.range.is_empty());
        assert_eq!(edit.range.start, text.len());
        let mut fixed = text.to_owned();
        fixed.replace_range(edit.range.start..edit.range.end, edit.replacement);
        assert!(parse_query(&fixed).is_ok());
        assert!(result.lineage.is_none());
    }
}

#[test]
fn invalidation_and_eviction() {
    let mut editor = Editor::new(Kumo::new(), 1);
    let b = Budget::default();
    let sql = "SELECT * FROM orders";
    let old = editor.inspect(sql, &b).unwrap();
    assert!(!old.complete());
    assert!(Arc::ptr_eq(&old, &editor.inspect(sql, &b).unwrap()));
    editor
        .refresh_schema(|| SchemaFile::parse_ddl("CREATE TABLE orders (id INT64)"))
        .unwrap();
    let known = editor.inspect(sql, &b).unwrap();
    assert_eq!(known.lineage.as_ref().unwrap().columns[0].name, "id");
    editor.inspect("SELECT 2", &b).unwrap();
    assert!(!Arc::ptr_eq(&known, &editor.inspect(sql, &b).unwrap()));
    assert!(editor.refresh_schema(|| Err("provider failed")).is_err());
    assert_eq!(editor.inspect(sql, &b).unwrap(), old);
    let mut disabled = Editor::new(Kumo::new(), 0);
    assert!(!Arc::ptr_eq(
        &disabled.inspect(sql, &b).unwrap(),
        &disabled.inspect(sql, &b).unwrap()
    ));
}

#[test]
fn cancellation_and_deadlines_never_cache_or_return_work() {
    let mut editor = Editor::new(Kumo::new(), 8);
    let sql = "SELECT 1 AS id";
    for stop_at in [Phase::Start, Phase::Parsed, Phase::Analyzed] {
        let budget = Budget::default();
        let token = budget.cancellation.clone();
        assert_eq!(
            editor.inspect_with(sql, &budget, |phase| {
                assert_ne!(phase, Phase::Cached);
                if phase == stop_at {
                    token.cancel();
                }
            }),
            Err(Stop::Cancelled)
        );
        assert_eq!(editor.inspect(sql, &budget), Err(Stop::Cancelled));
    }
    let budget = Budget {
        deadline: Some(Instant::now()),
        ..Budget::default()
    };
    assert_eq!(editor.inspect(sql, &budget), Err(Stop::Deadline));
    let b = Budget::default();
    assert!(editor.inspect(sql, &b).unwrap().complete());
    assert_eq!(
        editor.inspect_with(sql, &b, |p| if p == Phase::Cached {
            b.cancellation.cancel()
        }),
        Err(Stop::Cancelled)
    );
}

#[test]
fn batch_is_ordered_with_per_document_failures() {
    let drafts = [
        "SELECT 1",
        "SELECT (",
        "SELECT 'much too large'",
        "SELECT 2",
    ];
    let budget = Budget {
        max_bytes: 12,
        ..Budget::default()
    };
    let mut editor = Editor::new(Kumo::new(), 2);
    let results = editor.batch(drafts, &budget);
    assert!(results[0].as_ref().unwrap().complete());
    assert!(!results[1].as_ref().unwrap().complete());
    assert_eq!(results[2], Err(Stop::TooLarge));
    assert!(results[3].as_ref().unwrap().complete());
    let mut uncached = Editor::new(Kumo::new(), 0);
    for (result, text) in results.into_iter().zip(drafts) {
        assert_eq!(result, uncached.inspect(text, &budget));
    }
}

#[test]
fn stops_are_errors_and_debug_output_never_shows_cached_sql() {
    fn inspect_boxed(
        editor: &mut Editor,
        text: &str,
        budget: &Budget,
    ) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
        Ok(editor.inspect(text, budget)?.complete())
    }

    let secret = "SELECT ssn FROM secret_people";
    let mut editor = Editor::new(Kumo::new(), 4);
    let budget = Budget::default();
    assert!(inspect_boxed(&mut editor, secret, &budget).is_ok());
    assert_eq!(editor.cached(), 1);
    assert_eq!(editor.capacity(), 4);
    assert!(editor.engine().schema().is_empty());

    let debug = format!("{editor:?}");
    assert!(debug.contains("cached: 1"), "{debug}");
    assert!(
        !debug.contains("ssn") && !debug.contains("secret"),
        "{debug}"
    );
    assert!(format!("{budget:?}").contains("max_bytes"));

    let cancelled = Budget::default();
    cancelled.cancellation.cancel();
    let error = inspect_boxed(&mut editor, secret, &cancelled).unwrap_err();
    assert_eq!(error.downcast_ref::<Stop>(), Some(&Stop::Cancelled));
    for stop in [
        Stop::Cancelled,
        Stop::Deadline,
        Stop::TooLarge,
        Stop::TraceTimeout,
    ] {
        assert!(!stop.to_string().is_empty());
    }

    editor.clear();
    assert_eq!(editor.cached(), 0);
}
