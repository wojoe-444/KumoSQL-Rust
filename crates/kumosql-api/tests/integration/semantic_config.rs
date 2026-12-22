//! The `semantic:` key of `kumosql.yaml` end to end through `kumosql_api`: one resolver for every
//! command, several output specs planned together, and the semantic MCP tools of `mcp call`
//! reading the configured paths (and only paths inside the permitted folders). Names are invented.

use std::fs;
use std::path::{Path, PathBuf};

use kumosql_api::{
    cube_plan_output_specs_with_options, mcp_call_with_semantic, resolve_semantic, run,
    run_with_options, CostOptions, ErrorKind, ExistingCubeOptions, LoadedConfig, Request,
    RunOptions, SemanticOverrides, SemanticPaths, ToolArguments,
};
use serde_json::Value;

fn docs() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/examples")
}

/// A temporary folder removed on drop.
struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Scratch {
        let dir = std::env::temp_dir().join(format!(
            "kumosql_semantic_config_{tag}_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Scratch(dir)
    }

    fn write(&self, relative: &str, text: &str) -> PathBuf {
        let path = self.0.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, text).unwrap();
        path
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

const SECOND_SPEC: &str = "\
spec: kumosql/output-spec/v1
outputs:
  - id: orders_by_day
    source: orders
    group_by: [placed_on]
    measures: [order_count]
";

/// A folder with the documented example spec, a second spec and a file that is not a spec.
fn spec_folder(dir: &Scratch) -> PathBuf {
    let example = fs::read_to_string(docs().join("cube-plan-output-spec.yaml")).unwrap();
    dir.write("specs/a_sales.yaml", &example);
    dir.write("specs/b_orders.yaml", SECOND_SPEC);
    dir.write("specs/notes.yaml", "title: not a spec\n");
    dir.0.join("specs")
}

fn plan_specs(outputs: &[PathBuf], model: Option<&Path>) -> Result<Value, kumosql_api::CliError> {
    cube_plan_output_specs_with_options(
        None,
        outputs,
        model,
        &[],
        None,
        None,
        &CostOptions::default(),
        &ExistingCubeOptions::default(),
    )
    .map(|envelope| serde_json::to_value(&envelope.report).unwrap())
}

#[test]
fn the_resolver_puts_arguments_over_the_file_and_resolves_against_its_folder() {
    let dir = Scratch::new("resolver");
    let file = dir.write(
        "conf/kumosql.yaml",
        "malloy_ignore: [\"scratch/**\"]\nsemantic:\n  models: models\n  output_specs: [specs, more/one.yaml]\n  contracts: [contracts]\n  catalog: catalog.yaml\n  ignore: [\"draft/*.malloy\"]\n",
    );
    let config = LoadedConfig::load_file(&file).unwrap();
    let from_file = config.semantic_paths();
    let base = dir.0.join("conf");
    assert_eq!(from_file.models, Some(base.join("models")));
    assert_eq!(
        from_file.output_specs,
        vec![base.join("specs"), base.join("more/one.yaml")]
    );
    assert_eq!(from_file.contracts, vec![base.join("contracts")]);
    assert_eq!(from_file.catalog, Some(base.join("catalog.yaml")));
    assert_eq!(from_file.ignore, vec!["scratch/**", "draft/*.malloy"]);

    // an argument beats the file; a list argument replaces the whole list
    let given = resolve_semantic(
        Some(&config),
        &SemanticOverrides {
            models: Some(PathBuf::from("mine")),
            output_specs: vec![PathBuf::from("x.yaml")],
            ..Default::default()
        },
    );
    assert_eq!(given.models, Some(PathBuf::from("mine")));
    assert_eq!(given.output_specs, vec![PathBuf::from("x.yaml")]);
    assert_eq!(given.contracts, from_file.contracts);

    // without a file only the arguments count
    let none = resolve_semantic(None, &SemanticOverrides::default());
    assert!(none.is_empty());
    assert_eq!(none, SemanticPaths::default());

    // the run settings of the file carry the semantic paths
    let options = RunOptions::from_config(&config);
    assert_eq!(options.semantic, from_file);
    assert_eq!(options.malloy_ignore, from_file.ignore);
}

#[test]
fn the_models_folder_is_the_import_root_only_of_paths_inside_it() {
    let dir = Scratch::new("root");
    dir.write(
        "models/facts/orders.malloy",
        "source: x is bigquery.table('a.b')\n",
    );
    dir.write(
        "elsewhere/other.malloy",
        "source: y is bigquery.table('a.c')\n",
    );
    let semantic = SemanticPaths {
        models: Some(dir.0.join("models")),
        ..Default::default()
    };
    assert_eq!(
        semantic.models_root_for(&dir.0.join("models/facts/orders.malloy")),
        Some(dir.0.join("models"))
    );
    assert_eq!(
        semantic.models_root_for(&dir.0.join("elsewhere/other.malloy")),
        None
    );
    assert_eq!(SemanticPaths::default().models_root_for(&dir.0), None);
}

#[test]
fn several_specs_in_a_folder_are_planned_together() {
    let dir = Scratch::new("specs");
    let folder = spec_folder(&dir);
    let doc = plan_specs(&[folder], Some(&docs().join("cube-plan-model"))).unwrap();
    let semantic = &doc["semantic"];
    // the example's nine measures and the second spec's one; the notes file is skipped
    assert_eq!(semantic["measures_total"], 10, "{doc:#}");
    assert_eq!(semantic["measures_covered"], 9);
    assert_eq!(semantic["measures_from_base_table"], 1);
    assert_eq!(semantic["share_covered"].as_f64().unwrap(), 0.9);
    let ids: Vec<&str> = doc["outputs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["id"].as_str().unwrap())
        .collect();
    assert!(ids.contains(&"orders_by_day"), "{ids:?}");
    assert!(ids.contains(&"sales_by_region"), "{ids:?}");
}

#[test]
fn one_spec_plans_as_the_single_file_mode_does() {
    let spec = docs().join("cube-plan-output-spec.yaml");
    let model = docs().join("cube-plan-model");
    let single = run(
        &Request::CubePlanOutputs {
            request: None,
            outputs: spec.clone(),
            model: Some(model.clone()),
            contracts: None,
            policy: None,
            cost: CostOptions::default(),
            existing: Default::default(),
        },
        false,
    );
    let many = run(
        &Request::CubePlanOutputSpecs {
            request: None,
            outputs: vec![spec],
            model: Some(model),
            contracts: None,
            policy: None,
            cost: CostOptions::default(),
            existing: Default::default(),
        },
        false,
    );
    assert_eq!(single.exit_code, 0, "{}", single.stdout);
    assert_eq!(single.stdout, many.stdout);
}

#[test]
fn spec_folders_and_missing_inputs_are_named_errors() {
    let dir = Scratch::new("errors");
    dir.write("empty/notes.yaml", "title: x\n");
    let model = docs().join("cube-plan-model");
    let empty = plan_specs(&[dir.0.join("empty")], Some(&model)).unwrap_err();
    assert_eq!(empty.kind, ErrorKind::BadInput);
    assert!(
        empty.message.contains("holds no kumosql/output-spec/v1"),
        "{empty}"
    );
    let missing = plan_specs(&[dir.0.join("absent")], Some(&model)).unwrap_err();
    assert_eq!(missing.kind, ErrorKind::NotFound);
    let no_model = plan_specs(&[docs().join("cube-plan-output-spec.yaml")], None).unwrap_err();
    assert_eq!(no_model.kind, ErrorKind::BadArguments);
    assert!(no_model.message.contains("semantic.models"), "{no_model}");
    let nothing = plan_specs(&[], Some(&model)).unwrap_err();
    assert_eq!(nothing.kind, ErrorKind::BadArguments);
}

#[test]
fn the_schema_snapshot_no_longer_needs_emit_sqlx() {
    let dir = Scratch::new("schema");
    let schema = dir.write(
        "schema.json",
        r#"{"shop.orders": {"fields": [{"name": "order_id", "type": "INT64"}]}}"#,
    );
    let existing = ExistingCubeOptions {
        schema: Some(schema.clone()),
        ..Default::default()
    };
    assert_eq!(existing.schema_path(), Some(schema.as_path()));
    let doc = cube_plan_output_specs_with_options(
        None,
        &[docs().join("cube-plan-output-spec.yaml")],
        Some(&docs().join("cube-plan-model")),
        &[],
        None,
        None,
        &CostOptions::default(),
        &existing,
    );
    assert!(doc.is_ok(), "{:?}", doc.err());
    // a snapshot that does not exist is an error now that it is read
    let absent = ExistingCubeOptions {
        schema: Some(dir.0.join("absent.json")),
        ..Default::default()
    };
    assert!(cube_plan_output_specs_with_options(
        None,
        &[docs().join("cube-plan-output-spec.yaml")],
        Some(&docs().join("cube-plan-model")),
        &[],
        None,
        None,
        &CostOptions::default(),
        &absent,
    )
    .is_err());
}

const FD: &str = "\
schema: kumosql/fd-contract/v1
id: order_region
table: shop.orders
kind: entity
determinant: [order_id]
dependents: [region_id]
";

const STAND_IN: &str = r#"{"schema": "kumosql/stand-in/v1", "id": "s", "stand_in": "shop.raw_orders",
 "canonical": "shop.orders", "mode": "equivalent", "key_coverage": "exact", "keys": ["order_id"],
 "column_map": [{"stand_in": "amount", "canonical": "total"}]}"#;

/// A Dataform project with one model, and a semantic folder beside it.
fn project_and_semantic(dir: &Scratch) -> (PathBuf, SemanticPaths) {
    dir.write(
        "project/workflow_settings.yaml",
        "defaultProject: acme\ndefaultDataset: shop\n",
    );
    dir.write(
        "project/definitions/orders.sqlx",
        "config { type: \"table\" }\nSELECT 1 AS order_id, 2 AS region_id\n",
    );
    dir.write("semantic/contracts/fd.yaml", FD);
    dir.write("semantic/contracts/stand_in.json", STAND_IN);
    let semantic = SemanticPaths {
        models: Some(docs().join("cube-plan-model")),
        output_specs: vec![docs().join("cube-plan-output-spec.yaml")],
        contracts: vec![dir.0.join("semantic/contracts")],
        ..Default::default()
    };
    (dir.0.join("project"), semantic)
}

fn call(project: &Path, tool: &str, args: &str, semantic: &SemanticPaths) -> Value {
    let envelope = mcp_call_with_semantic(
        project,
        tool,
        &ToolArguments::Json(args.to_string()),
        None,
        semantic,
    )
    .unwrap_or_else(|e| panic!("{tool} {args}: {e}"));
    serde_json::to_value(&envelope.report).unwrap()["result"].clone()
}

#[test]
fn mcp_contract_tools_read_the_configured_contracts_and_skip_other_kinds() {
    let dir = Scratch::new("mcp_contracts");
    let (project, semantic) = project_and_semantic(&dir);
    let fd = call(&project, "check_fd_contracts", "{}", &semantic);
    assert_eq!(fd["counts"]["contracts_checked"], 1, "{fd:#}");
    assert_eq!(fd["counts"]["valid"], 1);
    assert_eq!(fd["contracts_from"], "semantic.contracts");
    assert_eq!(fd["counts"]["skipped_documents"], 1);
    let stand_ins = call(&project, "check_stand_ins", "{}", &semantic);
    assert_eq!(stand_ins["counts"]["contracts_checked"], 1, "{stand_ins:#}");
    assert_eq!(stand_ins["counts"]["skipped_documents"], 1);
    // inline text still wins over the configuration
    let inline = call(
        &project,
        "check_fd_contracts",
        &serde_json::json!({ "text": format!("{FD}---\n{FD}") }).to_string(),
        &semantic,
    );
    assert_eq!(inline["counts"]["contracts_checked"], 2);
    assert!(inline.get("contracts_from").is_none());
}

#[test]
fn mcp_cube_plan_plans_the_configured_specs() {
    let dir = Scratch::new("mcp_cube_plan");
    let (project, semantic) = project_and_semantic(&dir);
    let answer = call(&project, "cube_plan", "{}", &semantic);
    assert_eq!(answer["counts"]["measures_total"], 9, "{answer:#}");
    assert_eq!(answer["counts"]["measures_covered"], 8);
    assert_eq!(answer["counts"]["measures_from_base_table"], 1);
    assert!(answer["counts"]["cubes"].is_number(), "{answer:#}");
    // without configured specs the call says what to pass
    let error = mcp_call_with_semantic(
        &project,
        "cube_plan",
        &ToolArguments::Json("{}".into()),
        None,
        &SemanticPaths::default(),
    )
    .unwrap_err();
    assert_eq!(error.message, "no output spec to plan");
}

#[test]
fn mcp_path_arguments_stay_inside_the_permitted_folders() {
    let dir = Scratch::new("mcp_paths");
    let (project, _) = project_and_semantic(&dir);
    fs::create_dir_all(project.join("contracts")).unwrap();
    fs::write(project.join("contracts/fd.yaml"), FD).unwrap();
    let none = SemanticPaths::default();
    // a path inside the project folder is read
    let inside = call(
        &project,
        "check_fd_contracts",
        r#"{"paths": ["contracts"]}"#,
        &none,
    );
    assert_eq!(inside["counts"]["contracts_checked"], 1, "{inside:#}");
    assert_eq!(inside["contracts_from"], "paths");
    // the semantic folder beside the project is not permitted without configuration
    for given in [
        "../semantic/contracts",
        &dir.0.join("semantic/contracts").display().to_string(),
    ] {
        let args = serde_json::json!({ "paths": [given] }).to_string();
        let error = mcp_call_with_semantic(
            &project,
            "check_fd_contracts",
            &ToolArguments::Json(args),
            None,
            &none,
        )
        .unwrap_err();
        assert!(
            error.message.contains("inside the project folder"),
            "{given}: {error}"
        );
    }
    // text and paths together are refused
    let both = mcp_call_with_semantic(
        &project,
        "check_fd_contracts",
        &ToolArguments::Json(r#"{"text": "x: 1", "paths": ["contracts"]}"#.into()),
        None,
        &none,
    )
    .unwrap_err();
    assert_eq!(both.message, "pass text or paths, not both");
}

#[test]
fn a_run_with_config_options_gives_mcp_call_the_semantic_paths() {
    let dir = Scratch::new("mcp_run");
    let (project, semantic) = project_and_semantic(&dir);
    let options = RunOptions {
        semantic,
        ..RunOptions::default()
    };
    let output = run_with_options(
        &Request::McpCall {
            project_dir: project,
            tool: "check_fd_contracts".into(),
            arguments: ToolArguments::Json("{}".into()),
            schema: None,
            inputs: Default::default(),
        },
        false,
        None,
        &options,
    );
    assert_eq!(output.exit_code, 0, "{}", output.stdout);
    let doc: Value = serde_json::from_str(&output.stdout).unwrap();
    assert_eq!(doc["result"]["counts"]["contracts_checked"], 1, "{doc:#}");
}
