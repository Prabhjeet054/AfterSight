//! Grep for `format!(` next to a statement call. This file must not contain that macro.

use std::fs;
use std::path::Path;

pub(crate) fn assert_no_formatted_sql() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let needle = concat!("format", "!(");
    let triggers = [
        concat!("exe", "cute("),
        concat!("pre", "pare("),
        concat!("query_", "row("),
        concat!("query_", "map("),
        concat!("execute_", "batch("),
    ];
    let mut files = Vec::new();
    collect_rust(root, &mut files);
    assert!(files.len() > 3);
    for path in files {
        let text = fs::read_to_string(&path).expect("read");
        let lines: Vec<&str> = text.lines().collect();
        for (index, _) in lines.iter().enumerate() {
            let start = index.saturating_sub(8);
            let end = (index + 9).min(lines.len());
            let window = lines[start..end].join("\n");
            let formatted = window.contains(needle);
            let calls_sql = triggers.iter().any(|trigger| window.contains(trigger));
            assert!(
                !formatted || !calls_sql,
                "{} contains a formatted statement around line {}",
                path.display(),
                index + 1
            );
        }
    }
}

fn collect_rust(dir: &Path, files: &mut Vec<std::path::PathBuf>) {
    let entries = fs::read_dir(dir).expect("read_dir");
    for entry in entries {
        let entry = entry.expect("entry");
        let path = entry.path();
        if path.is_dir() {
            if path.file_name().is_some_and(|name| name == "target") {
                continue;
            }
            collect_rust(&path, files);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            files.push(path);
        }
    }
}
