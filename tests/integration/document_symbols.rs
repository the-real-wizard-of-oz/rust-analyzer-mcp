//! `rust_analyzer_symbols` is how a caller turns a file into positions for the
//! position-taking tools, so the position it reports must be the symbol's name.
//! rust-analyzer only says where the name is in the nested symbol shape; the
//! flat one starts at the doc comment or attribute above the item.

use super::direct::DirectServer;
use serde_json::{json, Value};
use test_support::IsolatedProject;

fn symbol<'a>(symbols: &'a Value, name: &str) -> &'a Value {
    symbols["symbols"]
        .as_array()
        .expect("symbols is a list")
        .iter()
        .find(|s| s["name"] == name)
        .unwrap_or_else(|| panic!("no symbol named {name} in {symbols}"))
}

#[test]
fn symbols_point_at_the_name_and_keep_their_members() {
    let project = IsolatedProject::new().expect("isolated project");
    let mut server = DirectServer::spawn(project.path(), &[]);

    let symbols = server.tool_payload(
        "rust_analyzer_symbols",
        json!({ "file_path": "src/lib.rs", "verbose": true }),
    );

    // `run` carries a doc comment on line 6; the name is on line 7.
    let run = symbol(&symbols, "run");
    assert_eq!(
        run["selectionRange"]["start"],
        json!({ "line": 7, "character": 7 }),
        "the reported position must be the name `run`, got {run}"
    );

    // Members come nested under their owner, not as siblings.
    let person = symbol(&symbols, "Person");
    let fields: Vec<&str> = person["children"]
        .as_array()
        .expect("a struct lists its fields as children")
        .iter()
        .filter_map(|c| c["name"].as_str())
        .collect();
    assert_eq!(fields, ["name", "age"]);

    // The position is usable as-is: hover there answers about `run`.
    let hover = loop {
        let hover = server.tool_payload(
            "rust_analyzer_hover",
            json!({ "file_path": "src/lib.rs", "line": 7, "character": 7 }),
        );
        if !hover.is_null() {
            break hover;
        }
        std::thread::sleep(std::time::Duration::from_millis(300));
    };
    assert!(
        hover.to_string().contains("fn run"),
        "hover at the reported position must describe `run`, got {hover}"
    );
}
