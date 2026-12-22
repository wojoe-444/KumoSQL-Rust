use kumosql_api::{run, Command, Request};
use std::process::Command as Process;

#[test]
fn binary_and_application_hosts_share_the_wire_format() {
    for sql in ["SELECT '雪' AS item", "SELECT (private_marker"] {
        let request = Request::Format {
            sql: sql.into(),
            sqlfluff: None,
            check: false,
        };
        let app = run(&request, false);
        let old = kumosql_cli::run(&request, false);
        let cli = Process::new(env!("CARGO_BIN_EXE_kumosql"))
            .args(["format", sql])
            .output()
            .unwrap();

        assert_eq!(app.stdout, old.stdout);
        assert_eq!(app.stderr, old.stderr);
        assert_eq!(app.exit_code, old.exit_code);
        assert_eq!(cli.status.code(), Some(app.exit_code));
        assert_eq!(cli.stdout, app.stdout.as_bytes());
        assert!(!app.stdout.contains("private_marker"));
        assert!(!String::from_utf8(cli.stderr)
            .unwrap()
            .contains("private_marker"));
        let doc: serde_json::Value = serde_json::from_str(&app.stdout).unwrap();
        let expected = if sql.contains("private_marker") {
            Command::Error
        } else {
            Command::Format
        };
        assert_eq!(doc["schema"], expected.schema_id());
    }
}
