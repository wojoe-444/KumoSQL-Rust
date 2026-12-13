use kumosql::{
    editor::{Budget, Editor},
    pipeline::SchemaFile,
    Kumo,
};

fn main() {
    let mut editor = Editor::new(Kumo::new(), 8);
    editor
        .refresh_schema(|| SchemaFile::parse_ddl("CREATE TABLE orders (id INT64)"))
        .unwrap();
    let inputs = ["SELECT * FROM orders", "SELECT (1"];
    for (index, outcome) in editor
        .batch(inputs, &Budget::default())
        .into_iter()
        .enumerate()
    {
        match outcome {
            Ok(result) => println!(
                "Document {index} has {} diagnostic(s)",
                result.diagnostics.len()
            ),
            Err(stop) => println!("Document {index} stopped ({stop:?})"),
        }
    }
}
