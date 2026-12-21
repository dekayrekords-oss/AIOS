//! Compile the production shell reader into the host fixture with Cargo.
use std::{env, fs, path::PathBuf};

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=../kernel/src/shell.rs");
    let package = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").expect("package directory"));
    let source = fs::read_to_string(package.join("../kernel/src/shell.rs"))
        .expect("read production shell");
    let mut found = 0;
    let mut in_reader = false;
    let mut complete = false;
    let mut reader = String::new();
    // Same column-zero start/end rules as the held shell-line sed extractor.
    for line in source.split_inclusive('\n') {
        let text = line.trim_end_matches(['\r', '\n']);
        if text.starts_with("fn read_line(") {
            found += 1;
            assert!(!in_reader && !complete, "shell reader must be unique");
            in_reader = true;
        }
        if in_reader {
            reader.push_str(line);
            if text == "}" {
                in_reader = false;
                complete = true;
            }
        }
    }
    assert_eq!(found, 1, "exactly one production shell reader");
    assert!(complete && !in_reader, "shell reader must close");
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo output directory"));
    fs::write(out.join("shell_read_line.rs"), reader).expect("write shell reader include");
}
