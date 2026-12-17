//! Embeds Steery's extension for pi and omp: every module of `plugin/extension/`, by file
//! name, for `setup.rs` to write into the runtime's config folder as one copy, a folder of
//! its own whose modules import each other by relative path. Only
//! `config.ts` holds placeholders that setup fills; a placeholder anywhere else fails the build.

use std::fmt::Write;
use std::path::Path;

fn main() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("plugin/extension");
    println!("cargo::rerun-if-changed={}", dir.display());
    let mut modules: Vec<_> = std::fs::read_dir(&dir)
        .expect("plugin/extension")
        .map(|entry| entry.expect("plugin/extension entry").path())
        .inspect(|path| assert!(!path.is_dir(), "{} is a folder: keep plugin/extension flat", path.display()))
        .filter(|path| {
            path.extension().is_some_and(|ext| ext == "ts")
                && !path.to_string_lossy().ends_with(".test.ts")
        })
        .collect();
    modules.sort();
    let mut out = String::from("&[\n");
    for path in &modules {
        let name = path.file_name().and_then(|name| name.to_str()).expect("a UTF-8 module name");
        let text = std::fs::read_to_string(path).expect("a UTF-8 module");
        assert!(
            name == "config.ts" || !text.contains("__STEERY_"),
            "{name} holds a placeholder: only config.ts may"
        );
        writeln!(out, "    ({name:?}, include_str!({:?})),", path.display()).unwrap();
    }
    out.push_str("]\n");
    let target = Path::new(&std::env::var("OUT_DIR").expect("OUT_DIR")).join("extension.rs");
    std::fs::write(target, out).expect("extension.rs");
}
