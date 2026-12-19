//! A Jupyter notebook as a compact timeline: cells, outputs and errors, per-cell cuts that say what
//! was cut, a hard cap.
//!
//! The fixture (tests/fixtures/region_analysis.ipynb) is synthetic and written by hand: a markdown
//! cell, a progress bar on stderr, a DataFrame result with an HTML form, a plot, a KeyError with an
//! ANSI-colored traceback, cells run out of order and a cell that never ran. Larger notebooks are
//! built in the test that needs them.

use std::path::{Path, PathBuf};

use kumosql_assets::bi_workbook::thousands;
use kumosql_assets::notebook_text::{
    self as N, parse_notebook, read_notebook, render_timeline, timeline, TimelineOptions,
    DEFAULT_MAX_CHARS,
};
use serde_json::json;

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/region_analysis.ipynb")
}

fn timeline_with(options: TimelineOptions) -> N::Timeline {
    timeline(&read_notebook(fixture()).unwrap(), &options).unwrap()
}

#[test]
fn header_lists_counts_run_order_and_every_error() {
    let data = timeline_with(TimelineOptions::default());
    assert_eq!(data.cells, 7);
    assert_eq!(
        serde_json::to_value(&data.cell_types).unwrap(),
        json!({"code": 6, "markdown": 1})
    );
    assert_eq!((data.code_cells_run, data.code_cells_not_run), (5, 1));
    assert_eq!(data.run_order, [2, 3, 4, 6, 5]);
    assert!(!data.run_in_order);
    assert_eq!(data.ran_after_a_later_cell, [5]);
    assert_eq!(
        serde_json::to_value(&data.errors).unwrap(),
        json!([{"cell": 6, "ename": "KeyError", "evalue": "'target'"}])
    );
    let text = render_timeline(&data, DEFAULT_MAX_CHARS);
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(
        lines[0],
        "notebook region_analysis.ipynb (nbformat 4.5, kernel python3, language python): 7 cells (6 code, 1 markdown)"
    );
    assert_eq!(
        lines[1],
        "code cells: 5 run, 1 not run; NOT run top to bottom: 1 cell ran after a cell below it (5); run order: 2, 3, 4, 6, 5"
    );
    assert_eq!(lines[2..4], ["errors (1):", "  cell 6: KeyError: 'target'"]);
}

#[test]
fn cells_show_source_outputs_and_errors_compactly() {
    let text = render_timeline(
        &timeline_with(TimelineOptions {
            output_lines: 4,
            ..TimelineOptions::default()
        }),
        DEFAULT_MAX_CHARS,
    );
    assert!(text.contains("[6] code, run 4") && text.contains("[7] code, not run"));
    assert!(text.contains("  ERROR KeyError: 'target'"));
    assert!(!text.contains("\x1b[")); // ANSI colors stripped from the traceback
    assert!(
        text.contains("    | ... 12 more traceback lines cut from the start (619 characters)"),
        "{text}"
    );
    let lines: Vec<&str> = text.lines().collect();
    let at = lines
        .iter()
        .position(|l| *l == "  ERROR KeyError: 'target'")
        .unwrap();
    assert_eq!(lines[at + 5], "    | KeyError: 'target'");
    // a DataFrame keeps its text form; its HTML and a plot's PNG are named with their size, never inlined
    assert!(
        text.contains("  result (also text/html 0.3 KB, not shown):")
            && text.contains("    = 1     East    0.24")
    );
    assert!(text.contains("  display (also image/png 0.1 KB, not shown):"));
    assert!(!text.contains("iVBOR") && !text.contains("<table"));
    // a progress bar that redraws its line shows what was shown last
    assert!(
        text.contains("    > Downloading: 100%|##########| 10/10")
            && !text.contains("Downloading: 10%")
    );
}

#[test]
fn per_cell_cuts_say_what_was_cut() {
    let long_source: String = (0..100).map(|i| format!("x{i} = {i}\n")).collect();
    let stream: String = (0..60).map(|i| format!("step {i}\n")).collect();
    let rows: Vec<String> = (0..50).map(|i| format!("row {i}")).collect();
    let notebook = json!({
        "nbformat": 4, "nbformat_minor": 5, "metadata": {},
        "cells": [
            {"cell_type": "code", "execution_count": 1, "metadata": {}, "source": long_source,
             "outputs": [{"output_type": "stream", "name": "stdout", "text": stream}]},
            {"cell_type": "code", "execution_count": 2, "metadata": {}, "source": format!("print('{}')", "a".repeat(2000)),
             "outputs": [{"output_type": "execute_result", "execution_count": 2, "metadata": {},
                          "data": {"text/plain": rows.join("\n")}}]},
        ],
    });
    let parsed = parse_notebook(&notebook.to_string(), "notebook.ipynb").unwrap();
    let data = timeline(
        &parsed,
        &TimelineOptions {
            source_lines: 10,
            output_lines: 6,
            ..TimelineOptions::default()
        },
    )
    .unwrap();
    let (first, second) = (&data.entries[0], &data.entries[1]);
    assert_eq!(first.source.len(), 10);
    let cut = first.source_cut.as_ref().unwrap();
    assert_eq!(cut.lines, 90);
    assert_eq!(
        cut.characters,
        (10..100)
            .map(|i| format!("x{i} = {i}").len() + 1)
            .sum::<usize>()
    );
    let stdout = first.outputs[0].text.as_ref().unwrap();
    assert_eq!(stdout[..2], ["step 0", "step 1"]);
    assert_eq!(stdout.last().unwrap(), "step 59");
    let middle: usize = (2..56).map(|i| format!("step {i}").len() + 1).sum();
    assert_eq!(
        stdout[2],
        format!(
            "... 54 more output lines cut from the middle ({} characters)",
            thousands(middle)
        )
    );
    assert!(second.source[0].ends_with(" ... (+1,709 characters)"));
    assert!(second.source[0].chars().count() < 400);
    let text = render_timeline(&data, DEFAULT_MAX_CHARS);
    assert!(text.contains("    ... 90 more source lines cut"));
    assert!(text.contains("    = ... 44 more output lines cut"));
}

fn big_notebook() -> N::Notebook {
    let mut cells = Vec::new();
    for i in 0..300 {
        let mut outputs = json!([{"output_type": "stream", "name": "stdout",
                                   "text": (0..40).map(|j| format!("line {j}\n")).collect::<String>()}]);
        if i == 250 {
            outputs = json!([{"output_type": "error", "ename": "ValueError", "evalue": "bad region",
                              "traceback": ["ValueError: bad region"]}]);
        }
        cells.push(
            json!({"cell_type": "code", "execution_count": i + 1, "metadata": {},
                          "source": format!("step({i})"), "outputs": outputs}),
        );
    }
    let notebook = json!({"nbformat": 4, "nbformat_minor": 4, "metadata": {}, "cells": cells});
    parse_notebook(&notebook.to_string(), "big.ipynb").unwrap()
}

#[test]
fn the_whole_text_has_a_hard_cap_and_names_the_cells_left_out() {
    let notebook = big_notebook();
    let data = timeline(&notebook, &TimelineOptions::default()).unwrap();
    for cap in [5_000, 12_000, 800] {
        let text = render_timeline(&data, cap);
        assert!(text.chars().count() <= cap);
        let last = text.lines().last().unwrap();
        assert!(
            last.starts_with("... ")
                && last.contains("cells not shown (")
                && last.contains("-300)"),
            "{last}"
        );
        assert!(last.contains(&format!("{}-character cap", thousands(cap))));
        assert!(text.contains("cell 251: ValueError: bad region")); // an error past the cap is still in the header
    }
    // a cell is never shown in part: every shown cell has its whole block
    let text = render_timeline(&data, 5_000);
    let shown = text.lines().filter(|l| l.starts_with('[')).count();
    assert_eq!(text.matches("    > line 39").count(), shown);
    // the cap holds even when the header alone is too long
    assert!(render_timeline(&data, 60).chars().count() <= 60);
}

#[test]
fn cells_and_errors_only_select_what_is_shown() {
    let pick = |cells: Option<&str>, errors_only: bool| {
        timeline_with(TimelineOptions {
            cells: cells.map(str::to_string),
            errors_only,
            ..TimelineOptions::default()
        })
    };
    let data = pick(Some("2,5-6"), false);
    assert_eq!(
        data.entries.iter().map(|e| e.cell).collect::<Vec<_>>(),
        [2, 5, 6]
    );
    assert_eq!(data.selected.as_deref(), Some(&[2, 5, 6][..]));
    assert_eq!(
        pick(None, true)
            .entries
            .iter()
            .map(|e| e.cell)
            .collect::<Vec<_>>(),
        [6]
    );
    assert_eq!(
        pick(Some("6-"), false)
            .entries
            .iter()
            .map(|e| e.cell)
            .collect::<Vec<_>>(),
        [6, 7]
    );
    let text = render_timeline(&pick(None, true), DEFAULT_MAX_CHARS);
    assert!(
        text.contains("showing 1 of 7 cells")
            && text.contains("[6] code, run 4")
            && !text.contains("[2] code")
    );
    let as_json = serde_json::to_value(pick(None, false)).unwrap();
    assert_eq!(as_json["errors"][0]["ename"], "KeyError");
    let error = timeline(
        &read_notebook(fixture()).unwrap(),
        &TimelineOptions {
            cells: Some("two".into()),
            ..TimelineOptions::default()
        },
    )
    .unwrap_err();
    assert!(error.0.contains("--cells"));
}

#[test]
fn files_that_are_not_notebooks_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("bad.ipynb"), "{not json").unwrap();
    assert!(read_notebook(dir.path().join("bad.ipynb"))
        .unwrap_err()
        .0
        .contains("not JSON"));
    std::fs::write(
        dir.path().join("old.ipynb"),
        json!({"nbformat": 3, "worksheets": []}).to_string(),
    )
    .unwrap();
    assert!(read_notebook(dir.path().join("old.ipynb"))
        .unwrap_err()
        .0
        .contains("nbformat 3"));
    std::fs::write(dir.path().join("list.ipynb"), "[]").unwrap();
    assert!(read_notebook(dir.path().join("list.ipynb"))
        .unwrap_err()
        .0
        .contains("not a Jupyter notebook"));
}
