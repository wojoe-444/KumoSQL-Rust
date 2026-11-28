//! Tableau workbooks as text, one-call questions, the lineage hook, and patches checked by parsing
//! the result again.
//!
//! The fixture (tests/fixtures/sales_overview.twb) is synthetic and written by hand: three
//! BigQuery data sources (one joining a table to a custom SQL query, one in both the legacy and
//! object-model relation forms, one custom SQL query with a Tableau parameter), calculated fields
//! that reference each other, a parameter, filters, formats, colors and two dashboards. Every test
//! copies it into a temporary folder before writing anything.

use std::io::Write;
use std::path::{Path, PathBuf};

use kumosql_assets::bi_workbook::patch::{self as P, Patch, Plan};
use kumosql_assets::bi_workbook::{
    self as B, find_field, find_table, open_workbook, read_workbook, render_find, render_text,
    tables_read, twbx, xml_edit, TextOptions,
};

const ORDERS: &str = "federated.0hgpf0j1fdpvv316shikk0mmdlec";
const PROFIT_RATIO: &str = "[Calculation_1368249927221915648]";

fn fixture() -> Vec<u8> {
    std::fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/sales_overview.twb"))
        .unwrap()
}

fn fixture_text() -> String {
    String::from_utf8(fixture()).unwrap()
}

fn book_at(dir: &Path, name: &str, data: &[u8]) -> (PathBuf, B::Workbook) {
    let path = dir.join(name);
    std::fs::write(&path, data).unwrap();
    let book = open_workbook(&path).unwrap();
    (path, book)
}

fn book(dir: &Path) -> (PathBuf, B::Workbook) {
    book_at(dir, "sales_overview.twb", &fixture())
}

fn split(data: &[u8]) -> Vec<&[u8]> {
    data.split(|&b| b == b'\n').collect()
}

/// The lines that differ; the two files must have the same number of lines.
fn changed_lines(before: &[u8], after: &[u8]) -> Vec<(Vec<u8>, Vec<u8>)> {
    let (old, new) = (split(before), split(after));
    assert_eq!(old.len(), new.len(), "a patch must not add or remove lines");
    old.iter()
        .zip(&new)
        .filter(|(a, b)| a != b)
        .map(|(a, b)| (a.to_vec(), b.to_vec()))
        .collect()
}

fn replace(haystack: &[u8], old: &[u8], new: &[u8]) -> Vec<u8> {
    let text = String::from_utf8_lossy(haystack).into_owned();
    text.replace(
        std::str::from_utf8(old).unwrap(),
        std::str::from_utf8(new).unwrap(),
    )
    .into_bytes()
}

/// Exactly `lines` lines changed, each by replacing `old` with `new` and nothing else.
fn assert_only(before: &[u8], after: &[u8], old: &[u8], new: &[u8], lines: usize) {
    let changed = changed_lines(before, after);
    assert_eq!(
        changed.len(),
        lines,
        "{:?}",
        changed
            .iter()
            .map(|(a, _)| String::from_utf8_lossy(a).into_owned())
            .collect::<Vec<_>>()
    );
    for (a, b) in changed {
        assert_eq!(
            replace(&a, old, new),
            b,
            "{:?}",
            String::from_utf8_lossy(&b)
        );
    }
}

fn contains(haystack: &[u8], needle: &str) -> bool {
    haystack
        .windows(needle.len())
        .any(|w| w == needle.as_bytes())
}

fn refused(result: Result<P::PatchResult, P::PatchRefused>) -> String {
    match result {
        Ok(r) => panic!("expected a refusal, got {:?}", r.changes),
        Err(e) => e.0,
    }
}

fn rename(field: &str, caption: &str, datasource: Option<&str>) -> Patch {
    Patch::RenameField {
        field: field.into(),
        new_caption: caption.into(),
        datasource: datasource.map(str::to_string),
    }
}

fn swap(datasource: &str) -> SwapBuilder {
    SwapBuilder {
        datasource: datasource.into(),
        project: None,
        dataset: None,
        billing_project: None,
        tables: Vec::new(),
        columns: Vec::new(),
    }
}

struct SwapBuilder {
    datasource: String,
    project: Option<String>,
    dataset: Option<String>,
    billing_project: Option<String>,
    tables: Vec<String>,
    columns: Vec<String>,
}

impl SwapBuilder {
    fn project(mut self, p: &str) -> Self {
        self.project = Some(p.into());
        self
    }
    fn dataset(mut self, d: &str) -> Self {
        self.dataset = Some(d.into());
        self
    }
    fn billing(mut self, b: &str) -> Self {
        self.billing_project = Some(b.into());
        self
    }
    fn table(mut self, t: &str) -> Self {
        self.tables.push(t.into());
        self
    }
    fn column(mut self, c: &str) -> Self {
        self.columns.push(c.into());
        self
    }
    fn build(self) -> Patch {
        Patch::SwapDatasource {
            datasource: self.datasource,
            project: self.project,
            dataset: self.dataset,
            billing_project: self.billing_project,
            tables: self.tables,
            columns: self.columns,
        }
    }
}

fn sheet_color(color: &str, sheet: &str) -> Patch {
    Patch::SetColor {
        color: color.into(),
        sheet: Some(sheet.into()),
        field: None,
        member: None,
        datasource: None,
    }
}

// ------------------------------------------------------------------------------------ the text view

#[test]
fn text_view_shows_sources_formulas_filters_sql_sheets_and_dashboards() {
    let dir = tempfile::tempdir().unwrap();
    let (_, book) = book(dir.path());
    let view = book.view();
    let text = render_text(&view, &TextOptions::default());
    assert_eq!(text, render_text(&book.view(), &TextOptions::default())); // deterministic
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(
        lines[0],
        "Tableau workbook sales_overview.twb (version 18.1): 3 data sources, 2 parameters, 5 worksheets, 2 dashboards, 0 problems"
    );
    let expected = [
        format!("DATA SOURCE Orders (sales)  [{ORDERS}]"),
        "  connection: bigquery project=acme-analytics dataset=sales billing_project=acme-bi".into(),
        "  table orders: acme-analytics.sales.orders".into(),
        "  custom SQL 'Customer Segments' reads: acme-analytics.crm.customers, acme-analytics.crm.segments".into(),
        "    | FROM `acme-analytics.crm.customers` AS c".into(),
        format!("    Profit Ratio = SUM([Profit]) / SUM([Sales])   {PROFIT_RATIO}"),
        "    High Margin = IF [Profit Ratio] >= [Parameters].[Margin Target] THEN \"High\" ELSE \"Normal\" END   [Calculation_5205031853421133824]".into(),
        "    Target Gap = SUM([Sales]) - SUM([Targets].[Target])   [Calculation_7714630129385267200]".into(),
        "    Margin Label = \"[Profit Ratio] is \" + STR(ROUND([Profit Ratio] * 100, 1)) + \"%\"   [Calculation_2817004532180725760]".into(),
        "  data source filter: Region in (\"Central\", \"East\", \"West\")".into(),
        "  Margin Target (real) = 0.25   [Parameter 1]".into(),
        "WORKSHEET Margin Trend".into(),
        "  uses: Orders (sales): Order Year, Profit Ratio, Sales; Parameters: Margin Target".into(),
        "  through calculations: Orders (sales): Order Date, Profit".into(),
        "  filter: SUM(Sales) >= 1000".into(),
        "  rows: Profit Ratio   cols: Order Year".into(),
        "  marks: Line, color #e15759".into(),
        "  filter: Region in (\"East\", \"West\")".into(),
        "DASHBOARD Overview: Sales by Region, Margin Trend".into(),
        "  filter control: Region (on Sales by Region)".into(),
        "  parameter control: Margin Target".into(),
        "DASHBOARD Margin Review: Margin Table, Targets vs Actual".into(),
    ];
    for line in expected {
        assert!(lines.contains(&line.as_str()), "missing {line:?}\n{text}");
    }
    assert!(view.problems.is_empty(), "{:?}", view.problems);
    serde_json::to_string(&view).unwrap(); // the JSON form is plain data
}

#[test]
fn text_view_is_capped_and_says_what_was_cut() {
    let dir = tempfile::tempdir().unwrap();
    let (_, book) = book(dir.path());
    let text = render_text(
        &book.view(),
        &TextOptions {
            max_chars: 600,
            ..TextOptions::default()
        },
    );
    assert!(text.chars().count() <= 600 + 200); // the cut note itself
    assert!(
        text.contains("... cut:")
            && text.contains("more lines")
            && text.contains("--sheet or --datasource")
    );
    let one = render_text(
        &book.view(),
        &TextOptions {
            sheet: Some("margin table".into()),
            ..TextOptions::default()
        },
    );
    assert!(
        one.contains("WORKSHEET Margin Table")
            && !one.contains("WORKSHEET Margin Trend")
            && !one.contains("DATA SOURCE")
    );
}

#[test]
fn shelves_filters_and_fields_resolve_instances() {
    let dir = tempfile::tempdir().unwrap();
    let (_, book) = book(dir.path());
    let view = book.view();
    let sheet = |name: &str| view.worksheets.iter().find(|s| s.name == name).unwrap();
    let shelves: Vec<(String, String)> = sheet("Sales by Region")
        .shelves
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    assert_eq!(
        shelves,
        vec![
            ("rows".to_string(), "Region".to_string()),
            ("cols".into(), "SUM(Sales)".into())
        ]
    );
    let captions =
        |fields: &[B::FieldRef]| fields.iter().map(|f| f.caption.clone()).collect::<Vec<_>>();
    assert_eq!(
        captions(&sheet("Margin Table").fields),
        ["High Margin", "Region"]
    );
    assert_eq!(
        captions(&sheet("Margin Table").through_calculations),
        ["Profit", "Profit Ratio", "Sales", "Margin Target"]
    );
    let blended: Vec<(String, String)> = sheet("Targets vs Actual")
        .fields
        .iter()
        .map(|f| (f.datasource.clone(), f.caption.clone()))
        .collect();
    assert!(blended.contains(&("Targets".into(), "Target".into())));
    assert!(blended.contains(&("Orders (sales)".into(), "Target Gap".into())));
}

// ------------------------------------------------------------------------------------------- find

#[test]
fn find_answers_which_sheets_use_a_calculated_field_and_its_formula_in_one_call() {
    let dir = tempfile::tempdir().unwrap();
    let (_, book) = book(dir.path());
    let result = find_field(&book.view(), "Profit Ratio", None);
    assert_eq!(result.matches.len(), 1);
    let m = &result.matches[0];
    assert_eq!(m.formula.as_deref(), Some("SUM([Profit]) / SUM([Sales])"));
    assert_eq!(
        m.formula_raw.as_deref(),
        Some("SUM([profit]) / SUM([sales])")
    );
    assert_eq!(m.name, PROFIT_RATIO);
    assert_eq!(m.datasource, "Orders (sales)");
    assert_eq!(m.reads, ["Profit", "Sales"]);
    assert_eq!(m.read_by, ["High Margin", "Margin Label"]);
    assert_eq!(m.sheets, ["Margin Trend"]);
    assert_eq!(m.sheets_through_calculations.len(), 1);
    assert_eq!(m.sheets_through_calculations[0].sheet, "Margin Table");
    assert_eq!(m.sheets_through_calculations[0].via, ["High Margin"]);
    let dashboards: Vec<(String, Vec<String>)> = m
        .dashboards
        .iter()
        .map(|d| (d.name.clone(), d.sheets.clone()))
        .collect();
    assert_eq!(
        dashboards,
        vec![
            ("Overview".to_string(), vec!["Margin Trend".to_string()]),
            (
                "Margin Review".to_string(),
                vec!["Margin Table".to_string()]
            )
        ]
    );
    // the internal name works too, with or without brackets and in any case
    assert_eq!(
        find_field(&book.view(), &PROFIT_RATIO.to_lowercase(), None).matches[0].caption,
        "Profit Ratio"
    );
    let out = render_find(&find_field(&book.view(), "profit ratio", None));
    assert!(out.contains("formula: SUM([Profit]) / SUM([Sales])"));
    assert!(out.contains("used directly by 1 sheet: Margin Trend"));
    assert!(
        out.contains("used through calculated fields by 1 sheet: Margin Table (via High Margin)")
    );
}

#[test]
fn find_lists_every_field_of_that_name_and_suggests_near_names() {
    let dir = tempfile::tempdir().unwrap();
    let (_, book) = book(dir.path());
    let view = book.view();
    let regions = find_field(&view, "Region", None).matches;
    assert_eq!(
        regions
            .iter()
            .map(|m| m.datasource.as_str())
            .collect::<Vec<_>>(),
        ["Orders (sales)", "Targets", "Returns"]
    );
    let orders = &regions[0];
    assert_eq!(
        orders.sheets,
        ["Sales by Region", "Margin Table", "Targets vs Actual"]
    );
    assert!(orders
        .filters
        .iter()
        .any(|f| f.sheet.as_deref() == Some("Sales by Region")
            && f.summary == "Region in (\"East\", \"West\")"));
    assert!(orders
        .filters
        .iter()
        .any(|f| f.datasource.as_deref() == Some("Orders (sales)")
            && f.summary == "Region in (\"Central\", \"East\", \"West\")"));
    assert_eq!(
        find_field(&view, "Region", Some("targets")).matches[0].sheets,
        ["Targets vs Actual"]
    );
    let missing = find_field(&view, "profit r", None);
    assert!(missing.matches.is_empty());
    assert_eq!(missing.suggestions.unwrap(), ["Profit Ratio"]);
    assert!(find_field(&view, "nope", None).matches.is_empty());
    let parameter = &find_field(&view, "margin target", None).matches[0];
    assert_eq!(parameter.kind, "parameter");
    assert_eq!(parameter.read_by, ["High Margin"]);
}

// ------------------------------------------------------------------------------- tables (lineage)

#[test]
fn tables_read_lists_connection_tables_and_custom_sql_tables() {
    let dir = tempfile::tempdir().unwrap();
    let (_, book) = book(dir.path());
    let all = tables_read(&book.view());
    let get = |name: &str| all.iter().find(|e| e.datasource == name).unwrap();
    let orders: Vec<(String, String, String)> = get("Orders (sales)")
        .tables
        .iter()
        .map(|t| (t.table.clone(), t.via.clone(), t.relation.clone()))
        .collect();
    assert_eq!(
        orders,
        vec![
            (
                "acme-analytics.sales.orders".to_string(),
                "table".to_string(),
                "orders".to_string()
            ),
            (
                "acme-analytics.crm.customers".into(),
                "custom_sql".into(),
                "Customer Segments".into()
            ),
            (
                "acme-analytics.crm.segments".into(),
                "custom_sql".into(),
                "Customer Segments".into()
            ),
        ]
    );
    // the object-model and legacy copies of one relation are one table
    assert_eq!(
        get("Targets")
            .tables
            .iter()
            .map(|t| t.table.as_str())
            .collect::<Vec<_>>(),
        ["acme-analytics.planning.sales_targets"]
    );
    // the CTE is not a table; the Tableau parameter does not stop the parse; `sales.orders` runs in
    // the billing project
    let returns = serde_json::to_value(&get("Returns").tables).unwrap();
    assert_eq!(
        returns,
        serde_json::json!([
            {"table": "acme-analytics.sales.returns", "via": "custom_sql", "relation": "Recent Returns"},
            {"table": "acme-bi.sales.orders", "written": "sales.orders", "completed_from": "billing project",
             "via": "custom_sql", "relation": "Recent Returns"},
        ])
    );
    assert!(all
        .iter()
        .all(|e| e.unparsed.is_empty() && e.connection_class.as_deref() == Some("bigquery")));
}

#[test]
fn custom_sql_that_does_not_parse_is_reported_never_guessed() {
    let dir = tempfile::tempdir().unwrap();
    let text = fixture_text();
    let start = text.find("SELECT c.customer_id,").unwrap();
    let end = start + text[start..].find("</relation>").unwrap();
    let broken = format!(
        "{}SELECT * FROM {{{{ ref('customers') }}}} WHERE region = 'West'{}",
        &text[..start],
        &text[end..]
    );
    let (_, book) = book_at(dir.path(), "sales_overview.twb", broken.as_bytes());
    let all = tables_read(&book.view());
    let orders = all
        .iter()
        .find(|e| e.datasource == "Orders (sales)")
        .unwrap();
    assert_eq!(
        orders
            .tables
            .iter()
            .map(|t| t.table.as_str())
            .collect::<Vec<_>>(),
        ["acme-analytics.sales.orders"]
    );
    assert_eq!(orders.unparsed.len(), 1);
    assert_eq!(orders.unparsed[0].relation, "Customer Segments");
    assert!(orders.unparsed[0].reason.contains("could not parse"));
    assert_eq!(
        find_table(&book.view(), "customers").unknown[0].relation,
        "Customer Segments"
    );
    let message = refused(P::run(
        &book,
        &swap("Orders (sales)").project("acme-staging").build(),
    ));
    assert!(message.contains("cannot be parsed"), "{message}");
}

#[test]
fn find_table_names_the_data_sources_sheets_and_dashboards_that_read_it() {
    let dir = tempfile::tempdir().unwrap();
    let (_, book) = book(dir.path());
    let result = find_table(&book.view(), "acme-analytics.crm.segments");
    let reads: Vec<(String, String)> = result
        .reads
        .iter()
        .map(|r| (r.datasource.clone(), r.read.relation.clone()))
        .collect();
    assert_eq!(
        reads,
        vec![(
            "Orders (sales)".to_string(),
            "Customer Segments".to_string()
        )]
    );
    assert!(result.sheets.contains(&"Margin Trend".to_string()));
    assert!(!result.sheets.contains(&"Returns by Reason".to_string()));
    assert_eq!(
        find_table(&book.view(), "returns").sheets,
        ["Returns by Reason"]
    );
}

// ---------------------------------------------------------------------------------------- patches

#[test]
fn rename_field_changes_only_its_captions_and_every_reference_follows() {
    let dir = tempfile::tempdir().unwrap();
    let (path, book) = book(dir.path());
    let before = std::fs::read(&path).unwrap();
    let result = P::run(&book, &rename("Profit Ratio", "Margin %", None)).unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), before); // a preview writes nothing
    assert_only(
        &before,
        &result.patched,
        b"caption='Profit Ratio'",
        b"caption='Margin %'",
        3,
    );
    let after = read_workbook(&result.patched, "x.twb").unwrap().view();
    let field = |name: &str| {
        after.datasources[0]
            .fields
            .iter()
            .find(|f| f.name == name)
            .unwrap()
            .clone()
    };
    // formulas that read it now show the new name; what they store (the internal name) is unchanged
    let high = field("[Calculation_5205031853421133824]");
    assert!(high.formula.unwrap().starts_with("IF [Margin %] >= "));
    assert!(high
        .formula_raw
        .unwrap()
        .starts_with("IF [Calculation_1368249927221915648] >= "));
    assert_eq!(after.worksheets[1].shelves["rows"], "Margin %");
    assert_eq!(
        find_field(&after, "Margin %", None).matches[0].sheets,
        ["Margin Trend"]
    );
    assert!(after.problems.is_empty());
    assert!(
        result
            .changes
            .iter()
            .any(|c| c.ends_with("/caption: 'Profit Ratio' -> 'Margin %'")),
        "{:?}",
        result.changes
    );
    assert!(result
        .changes
        .iter()
        .all(|c| c.contains("Profit Ratio") || c.contains("Margin %")));
    let text = result.render(40, None, "sales_overview.twb");
    assert!(
        text.contains("not written: this was a preview")
            && text.contains("view diff: the patched view equals")
    );
    assert!(
        text.contains("+    Margin % = SUM([Profit]) / SUM([Sales])"),
        "{text}"
    );
}

#[test]
fn rename_to_a_name_in_use_is_refused_and_nothing_is_written() {
    let dir = tempfile::tempdir().unwrap();
    let (path, book) = book(dir.path());
    let before = std::fs::read(&path).unwrap();
    let message = refused(P::run(&book, &rename("Profit Ratio", "sales", None)));
    assert!(
        message.contains("already has a field named 'Sales'"),
        "{message}"
    );
    assert_eq!(std::fs::read(&path).unwrap(), before);
    let message = refused(P::run(&book, &rename("Region", "Area", None)));
    assert!(message.contains("say which with --datasource"), "{message}");
}

#[test]
fn the_check_refuses_an_edit_that_misses_a_copy_or_breaks_a_formula() {
    // the re-parse and diff catch a wrong edit even when the planner is wrong: these planners are
    // deliberately buggy
    let dir = tempfile::tempdir().unwrap();
    let (_, book) = book(dir.path());
    let caption_in_the_data_source_only = |doc: &xml_edit::Document, _view: &B::WorkbookView| {
        let (own, _copies) = P::declarations(doc, ORDERS, "Calculation_1368249927221915648")?;
        let mut plan = Plan::new("rename without the sheet copies");
        P::set_attr(doc, &mut plan, own.unwrap(), "caption", "Margin %")?;
        plan.overrides.captions.insert(
            (
                ORDERS.to_string(),
                "Calculation_1368249927221915648".to_string(),
            ),
            "Margin %".to_string(),
        );
        Ok(plan)
    };
    let message = refused(P::run_with(
        &book,
        "buggy",
        &caption_in_the_data_source_only,
    ));
    assert!(
        message.contains("differs from the intended change"),
        "{message}"
    );

    let formula_to_a_field_that_does_not_exist =
        |doc: &xml_edit::Document, _view: &B::WorkbookView| {
            let ds = P::ds_element(doc, ORDERS)?;
            let t = &doc.tree;
            let column = t
                .children(ds)
                .iter()
                .copied()
                .find(|&c| t.get(c, "name") == Some("[Calculation_5205031853421133824]"))
                .unwrap();
            let calculation = t.children(column)[0];
            let mut plan = Plan::new("point High Margin at a missing field");
            let old = t.get(calculation, "formula").unwrap().to_string();
            P::set_attr(
                doc,
                &mut plan,
                calculation,
                "formula",
                &old.replace("[Calculation_1368249927221915648]", "[Calculation_0]"),
            )?;
            Ok(plan)
        };
    let message = refused(P::run_with(
        &book,
        "buggy",
        &formula_to_a_field_that_does_not_exist,
    ));
    assert!(
        message.contains("differs from the intended change"),
        "{message}"
    );

    let touches_more_than_it_plans = |doc: &xml_edit::Document, _view: &B::WorkbookView| {
        let (own, _) = P::declarations(doc, ORDERS, "sales")?;
        let mut plan = Plan::new("change an attribute without saying so");
        plan.edits
            .extend(doc.set_value(own.unwrap(), "role", "dimension")?);
        Ok(plan)
    };
    let message = refused(P::run_with(&book, "buggy", &touches_more_than_it_plans));
    assert!(message.contains("did not plan to"), "{message}");
}

#[test]
fn apply_and_output_write_only_when_asked() {
    let dir = tempfile::tempdir().unwrap();
    let (path, book) = book(dir.path());
    let before = std::fs::read(&path).unwrap();
    let result = P::run(&book, &rename("Profit Ratio", "Margin %", None)).unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), before);
    let copy = dir.path().join("copy.twb");
    P::write_result(&result, &copy).unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert!(contains(
        &std::fs::read(&copy).unwrap(),
        "caption='Margin %'"
    ));
    P::write_result(&result, &path).unwrap();
    let report = result.report(None);
    assert_eq!(
        report["sha256_before"],
        hex::encode(<sha2::Sha256 as sha2::Digest>::digest(&before))
    );
    assert_eq!(std::fs::read(&path).unwrap(), std::fs::read(&copy).unwrap());
    let mut names: Vec<String> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    assert_eq!(names, ["copy.twb", "sales_overview.twb"]); // no temporary file left
}

#[test]
fn apply_refuses_when_the_file_changed_since_it_was_read() {
    let dir = tempfile::tempdir().unwrap();
    let (path, book) = book(dir.path());
    let result = P::run(&book, &sheet_color("#000000", "Margin Trend")).unwrap();
    let mut data = std::fs::read(&path).unwrap();
    data.push(b'\n');
    std::fs::write(&path, data).unwrap();
    let message = P::write_result(&result, &path).unwrap_err().0;
    assert!(message.contains("changed on disk"), "{message}");
}

#[test]
fn swap_project_moves_connection_relation_and_custom_sql_tables() {
    let dir = tempfile::tempdir().unwrap();
    let (path, book) = book(dir.path());
    let before = std::fs::read(&path).unwrap();
    let result = P::run(
        &book,
        &swap("Orders (sales)").project("acme-staging").build(),
    )
    .unwrap();
    let changed = changed_lines(&before, &result.patched);
    assert_eq!(changed.len(), 4);
    for (old, new) in &changed {
        assert_eq!(&replace(old, b"acme-analytics", b"acme-staging"), new);
    }
    let after = tables_read(&read_workbook(&result.patched, "x.twb").unwrap().view());
    let orders = after
        .iter()
        .find(|e| e.datasource == "Orders (sales)")
        .unwrap();
    assert_eq!(
        orders
            .tables
            .iter()
            .map(|t| t.table.as_str())
            .collect::<Vec<_>>(),
        [
            "acme-staging.sales.orders",
            "acme-staging.crm.customers",
            "acme-staging.crm.segments"
        ]
    );
    assert!(result
        .checks
        .iter()
        .any(|c| c.contains("re-parsed with kumosql-sql")));
    // other data sources in the same project did not move
    assert!(contains(&result.patched, "acme-analytics.planning"));
}

#[test]
fn swap_dataset_edits_custom_sql_only_where_a_table_moves() {
    let dir = tempfile::tempdir().unwrap();
    let (path, book) = book(dir.path());
    let before = std::fs::read(&path).unwrap();
    let result = P::run(&book, &swap("Returns").dataset("sales_v2").build()).unwrap();
    let changed = changed_lines(&before, &result.patched);
    assert_eq!(changed.len(), 2, "{changed:?}");
    let first_old = String::from_utf8_lossy(&changed[0].0).trim().to_string();
    let first_new = String::from_utf8_lossy(&changed[0].1).trim().to_string();
    assert_eq!(
        first_new,
        first_old.replace("schema='sales'", "schema='sales_v2'")
    );
    assert_eq!(
        String::from_utf8_lossy(&changed[1].0).trim(),
        "FROM `acme-analytics.sales.returns`"
    );
    assert_eq!(
        String::from_utf8_lossy(&changed[1].1).trim(),
        "FROM `acme-analytics.sales_v2.returns`"
    );
    // `sales.orders` lives in the billing project, which did not move: it is left as written
    assert!(contains(
        &result.patched,
        "JOIN sales.orders AS o USING (order_id)"
    ));
    // the parameter inside the SQL is kept byte for byte
    assert!(contains(
        &result.patched,
        "INTERVAL &lt;[Parameters].[Parameter 2]&gt; DAY"
    ));
}

#[test]
fn swap_billing_project_keeps_what_short_names_read() {
    let dir = tempfile::tempdir().unwrap();
    let (_, book) = book(dir.path());
    let result = P::run(&book, &swap("Returns").billing("acme-bi-2").build()).unwrap();
    assert!(contains(
        &result.patched,
        "JOIN `acme-bi.sales.orders` AS o USING (order_id)"
    ));
    assert!(result
        .warnings
        .iter()
        .any(|w| w.contains("still reads the same table")));
    let after = tables_read(&read_workbook(&result.patched, "x.twb").unwrap().view());
    assert!(after
        .iter()
        .flat_map(|e| &e.tables)
        .any(|t| t.table == "acme-bi.sales.orders"));
}

#[test]
fn swap_table_changes_both_relation_copies() {
    let dir = tempfile::tempdir().unwrap();
    let (path, book) = book(dir.path());
    let before = std::fs::read(&path).unwrap();
    let result = P::run(
        &book,
        &swap("Targets")
            .table("sales_targets=sales_targets_2025")
            .build(),
    )
    .unwrap();
    assert_only(
        &before,
        &result.patched,
        b"[sales_targets]' type",
        b"[sales_targets_2025]' type",
        2,
    );
    let message = refused(P::run(&book, &swap("Targets").table("nope=other").build()));
    assert!(message.contains("reads no such table"), "{message}");
}

#[test]
fn swap_column_points_a_field_at_a_renamed_warehouse_column() {
    let dir = tempfile::tempdir().unwrap();
    let (path, book) = book(dir.path());
    let before = std::fs::read(&path).unwrap();
    let result = P::run(
        &book,
        &swap("Orders (sales)").column("region=sales_region").build(),
    )
    .unwrap();
    let changed: Vec<String> = changed_lines(&before, &result.patched)
        .into_iter()
        .map(|(_, b)| String::from_utf8_lossy(&b).trim().to_string())
        .collect();
    assert_eq!(
        changed,
        [
            "<map key='[region]' value='[orders].[sales_region]' />",
            "<remote-name>sales_region</remote-name>",
            "<remote-alias>sales_region</remote-alias>",
        ]
    );
    assert_eq!(
        result.changes,
        [format!("/datasources[{ORDERS}]/fields[[region]]/remote: 'orders.region' -> 'orders.sales_region'")]
    );
    let message = refused(P::run(
        &book,
        &swap("Orders (sales)")
            .column("segment_name=segment")
            .build(),
    ));
    assert!(message.contains("comes from custom SQL"), "{message}");
}

#[test]
fn swap_leaves_an_extract_alone_and_matches_tables_by_their_name_before_the_swap() {
    let dir = tempfile::tempdir().unwrap();
    let extract = "      <extract count='-1' enabled='true' units='records'>\n        <connection class='hyper' dbname='Data/Extracts/orders.hyper' schema='Extract' tablename='Extract'>\n          <relation name='Extract' table='[Extract].[Extract]' type='table' />\n        </connection>\n      </extract>\n";
    let anchor = "      <aliases enabled='yes' />\n      <column caption='Order Year'";
    let data = fixture_text()
        .replacen(anchor, &format!("{extract}{anchor}"), 1)
        .into_bytes();
    let (_, book) = book_at(dir.path(), "sales_overview.twb", &data);
    let result = P::run(
        &book,
        &swap("Orders (sales)")
            .project("acme-staging")
            .table("acme-analytics.sales.orders=orders_v2")
            .build(),
    )
    .unwrap();
    assert!(contains(
        &result.patched,
        "<relation name='Extract' table='[Extract].[Extract]' type='table' />"
    ));
    assert!(contains(
        &result.patched,
        "table='[acme-staging.sales].[orders_v2]'"
    ));
    // a column that a table and a custom SQL query both have is remapped in the table only
    let result = P::run(
        &book,
        &swap("Orders (sales)").column("customer_id=cust_id").build(),
    )
    .unwrap();
    assert!(contains(
        &result.patched,
        "<map key='[customer_id]' value='[orders].[cust_id]' />"
    ));
    assert!(contains(
        &result.patched,
        "<map key='[customer_id (Customer Segments)]' value='[Customer Segments].[customer_id]' />"
    ));
    assert_eq!(changed_lines(&data, &result.patched).len(), 3);
    let message = refused(P::run(
        &book,
        &swap("Orders (sales)").column("nope=other").build(),
    ));
    assert!(
        message.contains("reads no warehouse column 'nope'"),
        "{message}"
    );
}

#[test]
fn set_color_of_a_sheet_and_of_a_member() {
    let dir = tempfile::tempdir().unwrap();
    let (path, book) = book(dir.path());
    let before = std::fs::read(&path).unwrap();
    let result = P::run(&book, &sheet_color("#ff0000", "Margin Trend")).unwrap();
    assert_only(
        &before,
        &result.patched,
        b"value='#e15759'",
        b"value='#ff0000'",
        1,
    );
    let member = Patch::SetColor {
        color: "#112233".into(),
        sheet: None,
        field: Some("Region".into()),
        member: Some("East".into()),
        datasource: Some("Orders (sales)".into()),
    };
    let result = P::run(&book, &member).unwrap();
    assert_only(
        &before,
        &result.patched,
        b"to='#f28e2b'",
        b"to='#112233'",
        1,
    );
    let message = refused(P::run(&book, &sheet_color("#ff0000", "Sales by Region")));
    assert!(message.contains("no fixed mark color"), "{message}");
    let north = Patch::SetColor {
        color: "#ff0000".into(),
        sheet: None,
        field: Some("Region".into()),
        member: Some("North".into()),
        datasource: Some("Orders (sales)".into()),
    };
    let message = refused(P::run(&book, &north));
    assert!(
        message.contains("no assigned color") && message.contains("Central, East, West"),
        "{message}"
    );
    let message = refused(P::run(&book, &sheet_color("red", "Margin Trend")));
    assert!(message.contains("not a color"), "{message}");
}

#[test]
fn set_format_default_and_per_sheet_keep_entities() {
    let dir = tempfile::tempdir().unwrap();
    let (path, book) = book(dir.path());
    let before = std::fs::read(&path).unwrap();
    let format = |value: &str, field: &str, sheet: Option<&str>| Patch::SetFormat {
        format: value.into(),
        field: field.into(),
        sheet: sheet.map(str::to_string),
        datasource: None,
    };
    let result = P::run(&book, &format("p0.00%", "Profit Ratio", None)).unwrap();
    assert_only(
        &before,
        &result.patched,
        b"default-format='p0.0%'",
        b"default-format='p0.00%'",
        3,
    );
    // a format with quotes is escaped the way the file escapes it, and only the changed characters
    // are rewritten
    let result = P::run(&book, &format("c\"€\"#,##0.00", "Sales", None)).unwrap();
    assert_only(
        &before,
        &result.patched,
        "default-format='c&quot;$&quot;#,##0'".as_bytes(),
        "default-format='c&quot;€&quot;#,##0.00'".as_bytes(),
        5,
    ); // the data source and four sheet copies
    let result = P::run(
        &book,
        &format("p0.0%", "Profit Ratio", Some("Margin Trend")),
    )
    .unwrap();
    assert_only(
        &before,
        &result.patched,
        b"value='p0%'",
        b"value='p0.0%'",
        1,
    );
    let message = refused(P::run(
        &book,
        &format("p0%", "Profit Ratio", Some("Margin Table")),
    ));
    assert!(message.contains("no format of its own"), "{message}");
}

#[test]
fn a_field_with_no_caption_gets_one_where_tableau_would_write_it() {
    let dir = tempfile::tempdir().unwrap();
    let declared = "      <column caption='Return Reason' datatype='string' name='[return_reason]' role='dimension' type='nominal' />\n";
    let data = fixture_text()
        .replacen(
            declared,
            &format!("      <column datatype='string' name='[order_id]' role='dimension' type='nominal' />\n{declared}"),
            1,
        )
        .into_bytes();
    let (_, book) = book_at(dir.path(), "sales_overview.twb", &data);
    let result = P::run(&book, &rename("order_id", "Order Number", Some("Returns"))).unwrap();
    // the declaration and the sheet's copy had no caption: it is added in alphabetical place
    assert_only(
        &data,
        &result.patched,
        b"<column datatype='string' name='[order_id]'",
        b"<column caption='Order Number' datatype='string' name='[order_id]'",
        2,
    );
    // a field the data source never declares has nowhere to keep a caption
    let message = refused(P::run(&book, &rename("region", "Area", Some("Returns"))));
    assert!(message.contains("no <column> declaration"), "{message}");
}

#[test]
fn line_endings_and_untouched_bytes_survive_a_patch() {
    let dir = tempfile::tempdir().unwrap();
    let crlf = fixture_text()
        .replace("\r\n", "\n")
        .replace('\n', "\r\n")
        .into_bytes();
    let count = |data: &[u8]| data.windows(2).filter(|w| w == b"\r\n").count();
    let (_, book) = book_at(dir.path(), "sales_overview.twb", &crlf);
    let result = P::run(&book, &swap("Returns").dataset("sales_v2").build()).unwrap();
    assert_eq!(count(&result.patched), count(&crlf));
    assert_eq!(changed_lines(&crlf, &result.patched).len(), 2);
    // two table names on different lines of one custom SQL query: the line between them keeps its CRLF
    let result = P::run(
        &book,
        &swap("Orders (sales)").project("acme-staging").build(),
    )
    .unwrap();
    assert_eq!(count(&result.patched), count(&crlf));
    for (old, new) in changed_lines(&crlf, &result.patched) {
        assert_eq!(replace(&old, b"acme-analytics", b"acme-staging"), new);
    }
    // the same holds when the file is LF only
    let lf = fixture_text().replace("\r\n", "\n").into_bytes();
    let (_, book) = book_at(dir.path(), "lf.twb", &lf);
    let patched = P::run(
        &book,
        &swap("Orders (sales)").project("acme-staging").build(),
    )
    .unwrap()
    .patched;
    assert!(!patched.contains(&b'\r'));
    let mut bom = b"\xef\xbb\xbf".to_vec();
    bom.extend(fixture());
    let (_, book) = book_at(dir.path(), "bom.twb", &bom);
    let patched = P::run(&book, &sheet_color("#000000", "Margin Trend"))
        .unwrap()
        .patched;
    assert!(patched.starts_with(b"\xef\xbb\xbf<?xml"));
}

#[test]
fn the_scanner_agrees_with_the_xml_parser_and_edits_in_place() {
    let text = "<?xml version='1.0'?>\r\n<!-- c -->\r\n<a xmlns:u='http://u' b='1&amp;2' u:c=\"x&#10;y\r\nz\">\r\n  <d e='f &apos;q&apos;'>hi &lt;there&gt;</d><e/>\r\n</a>\r\n";
    let doc = xml_edit::scan(text).unwrap();
    let (d, e) = (1, 2);
    assert_eq!(doc.node(d).attr("e").unwrap().value, "f 'q'");
    assert_eq!(
        xml_edit::apply_edits(text, &doc.set_value(d, "e", "f 'Q' & more").unwrap()).unwrap(),
        text.replace("e='f &apos;q&apos;'", "e='f &apos;Q&apos; &amp; more'")
    );
    assert_eq!(
        xml_edit::apply_edits(text, &doc.set_value(d, "#text", "hi <you>").unwrap()).unwrap(),
        text.replace("&lt;there&gt;", "&lt;you&gt;")
    );
    assert_eq!(
        xml_edit::apply_edits(text, &doc.insert_attr(e, "k", "v", None).unwrap()).unwrap(),
        text.replace("<e/>", "<e k='v'/>")
    );
    assert_eq!(doc.node(0).expanded_attrs["{http://u}c"], "x\ny z");
    assert!(xml_edit::scan("<a><b></a>").is_err());
}

// ------------------------------------------------------------------------------------------ .twbx

fn package(dir: &Path, twb: Option<&[u8]>) -> PathBuf {
    let path = dir.join("Sales Overview.twbx");
    let file = std::fs::File::create(&path).unwrap();
    let mut archive = zip::ZipWriter::new(file);
    let when = zip::DateTime::from_date_and_time(2024, 5, 6, 7, 8, 10).unwrap();
    let deflated = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated)
        .last_modified_time(when);
    let stored = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Stored)
        .last_modified_time(when);
    let fixture = fixture();
    archive.start_file("Sales Overview.twb", deflated).unwrap();
    archive.write_all(twb.unwrap_or(&fixture)).unwrap();
    let extract: Vec<u8> = (0..64).flat_map(|_| 0u8..=255).collect();
    archive
        .start_file("Data/Extracts/orders.hyper", stored)
        .unwrap();
    archive.write_all(&extract).unwrap();
    archive.start_file("Image/logo.png", deflated).unwrap();
    archive
        .write_all(&b"\x89PNG not really".repeat(40))
        .unwrap();
    archive.finish().unwrap();
    path
}

#[test]
fn twbx_is_read_like_the_twb_it_holds() {
    let dir = tempfile::tempdir().unwrap();
    let path = package(dir.path(), None);
    let book = open_workbook(&path).unwrap();
    assert_eq!(book.kind, B::WorkbookKind::Twbx);
    assert_eq!(book.member.as_deref(), Some("Sales Overview.twb"));
    let mut view = book.view();
    assert_eq!(
        view.package.as_ref().unwrap().workbook,
        "Sales Overview.twb"
    );
    let mut plain = read_workbook(&fixture(), "Sales Overview.twb")
        .unwrap()
        .view();
    view.file = None;
    view.package = None;
    plain.file = None;
    assert_eq!(view, plain);
    assert_eq!(
        find_field(&view, "Profit Ratio", None).matches[0].sheets,
        ["Margin Trend"]
    );
}

#[test]
fn twbx_patch_rewrites_only_the_workbook_member() {
    let dir = tempfile::tempdir().unwrap();
    let path = package(dir.path(), None);
    let before = std::fs::read(&path).unwrap();
    let book = open_workbook(&path).unwrap();
    let result = P::run(&book, &rename("Profit Ratio", "Margin %", None)).unwrap();
    assert!(result.checks.iter().any(|c| c.contains("byte for byte")));
    P::write_result(&result, &path).unwrap();
    let after = std::fs::read(&path).unwrap();
    let old = twbx::raw_members(&before).unwrap();
    let new = twbx::raw_members(&after).unwrap();
    assert_eq!(
        old.iter().map(|(n, _)| n.clone()).collect::<Vec<_>>(),
        new.iter().map(|(n, _)| n.clone()).collect::<Vec<_>>()
    );
    for name in ["Data/Extracts/orders.hyper", "Image/logo.png"] {
        let a = &old.iter().find(|(n, _)| n == name).unwrap().1;
        let b = &new.iter().find(|(n, _)| n == name).unwrap().1;
        assert_eq!(a, b, "{name}: header and stored bytes, byte for byte");
    }
    // the independent zip reader opens it and every checksum holds
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(after.clone())).unwrap();
    for i in 0..archive.len() {
        let mut file = archive.by_index(i).unwrap();
        std::io::copy(&mut file, &mut std::io::sink()).unwrap();
    }
    let twb = twbx::read_member(&after, "Sales Overview.twb").unwrap();
    assert_only(
        &fixture(),
        &twb,
        b"caption='Profit Ratio'",
        b"caption='Margin %'",
        3,
    );
}

#[test]
fn twbx_with_two_workbooks_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("two.twbx");
    let mut archive = zip::ZipWriter::new(std::fs::File::create(&path).unwrap());
    for name in ["a.twb", "b.twb"] {
        archive
            .start_file(name, zip::write::SimpleFileOptions::default())
            .unwrap();
        archive.write_all(&fixture()).unwrap();
    }
    archive.finish().unwrap();
    let message = open_workbook(&path).unwrap_err().0;
    assert!(message.contains("exactly one .twb"), "{message}");
}

#[test]
fn other_files_are_refused_with_a_clear_message() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("x.pbix"), b"PK").unwrap();
    let message = open_workbook(dir.path().join("x.pbix")).unwrap_err().0;
    assert!(message.contains("only Tableau workbooks"), "{message}");
    std::fs::write(
        dir.path().join("bad.twb"),
        "<workbook><datasources></workbook>",
    )
    .unwrap();
    let message = open_workbook(dir.path().join("bad.twb")).unwrap_err().0;
    assert!(message.contains("not well-formed"), "{message}");
}

#[test]
fn show_json_and_tables_text() {
    let dir = tempfile::tempdir().unwrap();
    let (_, book) = book(dir.path());
    let view = serde_json::to_value(book.view()).unwrap();
    let names: Vec<&str> = view["worksheets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            "Sales by Region",
            "Margin Trend",
            "Margin Table",
            "Targets vs Actual",
            "Returns by Reason"
        ]
    );
    let text = B::render_tables(&book.view());
    assert!(
        text.contains("acme-bi.sales.orders  (custom SQL 'Recent Returns', written sales.orders, completed from the billing project)"),
        "{text}"
    );
}
