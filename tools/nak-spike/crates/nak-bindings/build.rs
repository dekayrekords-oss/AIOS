use std::env;
use std::path::PathBuf;

fn main() {
    let mesa = env::var("MESA_SRC").expect("MESA_SRC must be set");
    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());

    // Trimmed equivalent of nak_bindings from src/nouveau/compiler/meson.build
    // at Mesa a667be68f1: only the public + internal NAK headers. drm /
    // nouveau_ws allowlist entries exist in-tree only for the hardware tests
    // (nak/hw_runner.rs, cfg(test)) and are dropped here, as is libdrm, which
    // this Mac does not have.
    let bindings = bindgen::Builder::default()
        .header("include/nak_bindings_trimmed.h")
        .clang_arg("-Wno-padded")
        .clang_arg(format!("-I{mesa}/src"))
        .clang_arg(format!("-I{mesa}/include"))
        .clang_arg(format!("-I{mesa}/src/compiler/nir"))
        .clang_arg(format!("-I{mesa}/src/compiler"))
        .clang_arg(format!("-I{mesa}/src/util"))
        .clang_arg(format!("-I{mesa}/src/nouveau/compiler"))
        .clang_arg(format!("-I{mesa}/src/nouveau/headers"))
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
        .allowlist_function("nak_.*")
        .allowlist_type("nak_.*")
        .allowlist_type("nv_.*")
        .allowlist_var("NAK_.*")
        .allowlist_var("NVIDIA_VENDOR_ID")
        // compiler_rs_bindgen_blocklist from src/nouveau/compiler/meson.build:
        // every type the compiler crate's bindings already owns is blocked here,
        // so NIR structs resolve through compiler::bindings (one type only).
        .blocklist_type("glsl_.*")
        .blocklist_type("pipe_format.*")
        // Consts-style bindgen also emits the u_format macros/consts at top
        // level; they must come only from mesa_util::format::pipe_format.
        .blocklist_item("PIPE_FORMAT_.*")
        .blocklist_type("gl_frag_depth_layout")
        .blocklist_type("exec_list")
        .blocklist_type("exec_node")
        .blocklist_type("float_controls")
        .blocklist_type("gc_ctx")
        .blocklist_type("gl_access_qualifier")
        .blocklist_type("gl_frag_result")
        .blocklist_type("gl_interp_mode")
        .blocklist_type("mesa_shader_stage")
        .blocklist_type("gl_subgroup_size")
        .blocklist_type("gl_system_value")
        .blocklist_type("gl_tess_spacing")
        .blocklist_type("gl_varying_slot")
        .blocklist_type("gl_vert_attrib")
        .blocklist_type("glsl_sampler_dim")
        .blocklist_type("glsl_type")
        .blocklist_type("glsl_matrix_layout")
        .blocklist_type("nir_.*")
        .blocklist_type("mesa_scope")
        .blocklist_type("mesa_prim")
        .blocklist_type("shader_info")
        .blocklist_type("tess_primitive_mode")
        .blocklist_type("u_printf_info")
        .blocklist_type("util_dynarray")
        .default_enum_style(bindgen::EnumVariation::Consts)
        .prepend_enum_name(false)
        .derive_default(true)
        // Mesa's nak_bindings.rs begins with this raw line so the blocked
        // compiler-crate types in nak_* signatures resolve as before.
        .raw_line("use compiler::bindings::*;")
        .clang_arg("-Wno-padded")
        .generate_inline_functions(true)
        .generate()
        .expect("bindgen failed for nak_bindings_trimmed.h");

    bindings
        .write_to_file(out_dir.join("nak_bindings.rs"))
        .unwrap();
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=include/nak_bindings_trimmed.h");
}