//! Compile production source fragments into the host fixtures with Cargo.
use std::{env, fs, path::PathBuf};

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=../kernel/src/shell.rs");
    println!("cargo:rerun-if-changed=../kernel/src/main.rs");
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

    // Keep the status expression inline in main: the held boot-gate fixture
    // extracts it with only raw_boot_message and a u64-backed Status available.
    let main = fs::read_to_string(package.join("../kernel/src/main.rs")).expect("read boot source");
    let begin = "// BEGIN PRE_EXIT_STATUS_HEX";
    let end = "// END PRE_EXIT_STATUS_HEX";
    assert_eq!(main.matches(begin).count(), 1, "one status expression start");
    assert_eq!(main.matches(end).count(), 1, "one status expression end");
    let (_, after) = main.split_once(begin).expect("status expression start");
    let (hex, _) = after.split_once(end).expect("status expression end");
    let include = [
        "macro_rules! boot_status_hex { ($status:expr) => {{ let status = $status;\n",
        hex,
        "\n }}; }\n",
    ].concat();
    fs::write(out.join("boot_status_hex.rs"), include).expect("write status expression include");
}
