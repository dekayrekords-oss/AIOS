use std::env;
use std::path::PathBuf;

fn main() {
    let mesa = env::var("MESA_SRC").expect("MESA_SRC must be set");
    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());

    // Mirrors _util_bindgen_args in src/util/rust/meson.build at Mesa a667be68f1:
    // allowlist util_.*format_.* / PIPE_FORMAT_.*, rustified pipe_format, and
    // wrap_static_fns (Mesa writes the wrapper via output_inline_wrapper; the
    // bindgen crate does the same through wrap_static_fns_path). The wrapper .c
    // is compiled here so the *_extern symbols exist at link time.
    let wrapper = out_dir.join("util_bindings_inline_wrapper.c");
    let bindings = bindgen::Builder::default()
        .header(format!("{mesa}/src/util/rust/util_bindgen.h"))
        .clang_arg(format!("-I{mesa}/src"))
        .clang_arg(format!("-I{mesa}/include"))
        .clang_arg(format!("-I{mesa}/src/util/format"))
        .clang_arg("-DHAVE_PTHREAD=1")
        .clang_arg("-DHAVE_FUNC_ATTRIBUTE_PACKED=1")
        .clang_arg("-DHAVE_FUNC_ATTRIBUTE_PURE=1")
        .clang_arg("-DHAVE_FUNC_ATTRIBUTE_CONST=1")
        .clang_arg("-DHAVE_FUNC_ATTRIBUTE_FORMAT=1")
        .clang_arg("-DHAVE_FUNC_ATTRIBUTE_RETURNS_NONNULL=1")
        .clang_arg("-DHAVE_FUNC_ATTRIBUTE_MALLOC=1")
        .clang_arg("-DHAVE_FUNC_ATTRIBUTE_FLATTEN=1")
        .clang_arg("-DHAVE_FUNC_ATTRIBUTE_COLD=1")
        .clang_arg("-DHAVE_STRUCT_TIMESPEC=1")
        .allowlist_function("util_.*format_.*")
        .allowlist_var("PIPE_FORMAT_.*")
        .allowlist_type("pipe_format")
        .allowlist_type("util_format_.*")
        .rustified_enum("pipe_format")
        .rustified_enum("util_format_layout")
        .default_enum_style(bindgen::EnumVariation::Consts)
        .prepend_enum_name(false)
        .generate_inline_functions(false)
        .wrap_static_fns(true)
        .wrap_static_fns_path(&wrapper)
        .derive_default(true)
        .generate()
        .expect("bindgen failed for util_bindings.h");

    bindings
        .write_to_file(out_dir.join("util_bindings.rs"))
        .unwrap();

    cc::Build::new()
        .file(&wrapper)
        .include(format!("{mesa}/src"))
        .include(format!("{mesa}/include"))
        .include(format!("{mesa}/src/util"))
        .include(format!("{mesa}/src/util/format"))
        .define("HAVE_PTHREAD", "1")
        .define("HAVE_FUNC_ATTRIBUTE_PACKED", "1")
        .define("HAVE_FUNC_ATTRIBUTE_PURE", "1")
        .define("HAVE_FUNC_ATTRIBUTE_CONST", "1")
        .define("HAVE_FUNC_ATTRIBUTE_FORMAT", "1")
        .define("HAVE_FUNC_ATTRIBUTE_RETURNS_NONNULL", "1")
        .define("HAVE_FUNC_ATTRIBUTE_MALLOC", "1")
        .define("HAVE_FUNC_ATTRIBUTE_FLATTEN", "1")
        .define("HAVE_FUNC_ATTRIBUTE_COLD", "1")
        .define("HAVE_STRUCT_TIMESPEC", "1")
        .compile("util_rust_bindings_c");

    println!("cargo:rerun-if-changed=build.rs");
}