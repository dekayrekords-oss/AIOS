use std::env;
use std::path::PathBuf;

fn main() {
    let mesa = env::var("MESA_SRC").expect("MESA_SRC must be set");
    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());

    // Mirrors _compiler_bindgen_args in src/compiler/rust/meson.build at Mesa
    // a667be68f1 (allowlists kept verbatim; glsl_* fn/types trimmed because NAK
    // compile-only touches none of them, which also drops the builtin_types.h
    // chain). Same wrap_static_fns + inline wrapper mechanism as Mesa.
    let wrapper = out_dir.join("compiler_bindings_inline_wrapper.c");
    let mut builder = bindgen::Builder::default()
        .header(format!("{mesa}/src/compiler/rust/bindings.h"))
        .clang_arg(format!("-I{mesa}/src"))
        .clang_arg(format!("-I{mesa}/include"))
        .clang_arg(format!("-I{mesa}/src/compiler/nir"))
        .clang_arg(format!("-I{mesa}/src/compiler"))
        .clang_arg(format!("-I{mesa}/src/util"))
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
        // vars
        .allowlist_var("NIR_.*")
        .allowlist_var("nir_.*_infos")
        .allowlist_var("rust_.*")
        // functions
        .allowlist_function("_mesa_shader_stage_to_string")
        .allowlist_function("_mesa_.*half.*")
        .allowlist_function("_mesa_.*float16.*")
        .allowlist_function("nir_.*")
        .allowlist_function("compiler_rs_.*")
        .allowlist_function("u_memstream.*")
        .allowlist_function("util_dynarray.*")
        // types (from _compiler_binding_types; glsl_type/glsl_matrix_layout kept
        // since shader_info's union references them transitively)
        .allowlist_type("exec_list")
        .allowlist_type("exec_node")
        .allowlist_type("float_controls")
        .allowlist_type("gc_ctx")
        .allowlist_type("gl_access_qualifier")
        .allowlist_type("gl_frag_result")
        .allowlist_type("gl_interp_mode")
        .allowlist_type("mesa_shader_stage")
        .allowlist_type("gl_subgroup_size")
        .allowlist_type("gl_system_value")
        .allowlist_type("gl_tess_spacing")
        .allowlist_type("gl_varying_slot")
        .allowlist_type("gl_vert_attrib")
        .allowlist_type("glsl_sampler_dim")
        .allowlist_type("glsl_matrix_layout")
        .allowlist_type("nir_.*")
        .allowlist_type("mesa_scope")
        .allowlist_type("mesa_prim")
        .allowlist_type("shader_info")
        .allowlist_type("tess_primitive_mode")
        .allowlist_type("u_printf_info")
        .allowlist_type("util_dynarray")
        .allowlist_type("u_memstream")
        // nir_intrinsic_instr's union drags pipe_format in transitively; the Rust
        // side reads image formats through mesa_util::format::pipe_format, so
        // the type is blocklisted here (with its constants) and re-imported
        // from mesa_util for the struct fields that still mention it.
        .blocklist_type("pipe_format")
        .blocklist_item("PIPE_FORMAT_.*")
        .raw_line("use mesa_util::format::pipe_format;")
        .default_enum_style(bindgen::EnumVariation::Consts)
        .prepend_enum_name(false)
        .derive_default(true)
        .generate_inline_functions(false)
        .wrap_static_fns(true)
        .wrap_static_fns_path(&wrapper)
        .clang_arg("-Wno-padded");

    let bindings = builder
        .generate()
        .expect("bindgen failed for compiler bindings.h");

    bindings
        .write_to_file(out_dir.join("bindings.rs"))
        .unwrap();

    // The C helpers behind compiler_rs_* (mirrors _libcompiler_c) plus the
    // bindgen inline wrapper that defines the wrapped *_extern symbols.
    cc::Build::new()
        .file(format!("{mesa}/src/compiler/rust/rust_helpers.c"))
        .file(&wrapper)
        .include(format!("{mesa}/src"))
        .include(format!("{mesa}/include"))
        .include(format!("{mesa}/src/compiler"))
        .include(format!("{mesa}/src/compiler/nir"))
        .include(format!("{mesa}/src/util"))
        .include(format!("{mesa}/src/util/format"))
        .define("HAVE_RUST_HELPERS", "1")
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
        .compile("compiler_c_helpers");

    println!("cargo:rerun-if-changed=build.rs");
}