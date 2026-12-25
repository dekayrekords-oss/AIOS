//! Compile production source fragments into the host fixtures with Cargo.
use std::{env, fs, path::PathBuf};

// The same compile-time production-source inclusion approach as the other
// file-command fixture; only ls needs the directory-listing I/O surface.
fn write_ls_fixture(package: &PathBuf) {
    println!("cargo:rerun-if-changed=../kernel/src/filecmd.rs");
    let source = fs::read_to_string(package.join("../kernel/src/filecmd.rs"))
        .expect("read production listing commands");
    let lines: Vec<_> = source.split_inclusive('\n').collect();
    let mut listing = String::new();
    let constants: Vec<_> = lines.iter()
        .filter(|line| line.starts_with("pub const MAX_LS_ENTRIES:")).collect();
    assert_eq!(constants.len(), 1, "one listing cap");
    listing.push_str(constants[0]);
    for prefix in [
        "pub enum FileCmdError {",
        "impl FileCmdError {",
        "pub struct Listing {",
        "impl Listing {",
        "fn map_open_error(",
        "pub fn ls(",
        "fn ls_with_reserve(",
    ] {
        let starts: Vec<_> = lines.iter().enumerate()
            .filter(|(_, line)| line.starts_with(prefix)).map(|(i, _)| i).collect();
        assert_eq!(starts.len(), 1, "one listing block: {prefix}");
        let start = starts[0];
        if prefix == "pub enum FileCmdError {" {
            let derive = lines[start - 1];
            assert!(derive.starts_with("#[derive("), "keep production error traits");
            listing.push_str(derive);
        }
        let mut closed = false;
        for line in &lines[start..] {
            listing.push_str(line);
            if line.trim_end_matches(['\r', '\n']) == "}" {
                closed = true;
                break;
            }
        }
        assert!(closed, "closed listing block: {prefix}");
        listing.push('\n');
    }
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo output directory"));
    fs::write(out.join("filecmd_ls.rs"), listing).expect("write listing include");
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=../kernel/src/shell.rs");
    println!("cargo:rerun-if-changed=../kernel/src/main.rs");
    let package = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").expect("package directory"));
    write_ls_fixture(&package);
    write_fileio_mount_fixture(&package);
    write_acpi_xsdt_fixture(&package);
    write_fallback_present_fixture(&package);
    write_i8042_fail_fixture(&package);
    write_ap_trampoline_fixture(&package);
    write_bar_retire_policy_fixture(&package);

    println!("cargo:rerun-if-changed=../storage/exfat/src/tier.rs");
    let tier = fs::read_to_string(package.join("../storage/exfat/src/tier.rs"))
        .expect("read production tier path policy");
    let lines: Vec<_> = tier.split_inclusive('\n').collect();
    let mut policy = String::new();
    for prefix in ["fn key_of(", "fn cached_parent_matches("] {
        let starts: Vec<_> = lines.iter().enumerate()
            .filter(|(_, line)| line.starts_with(prefix)).map(|(i, _)| i).collect();
        assert_eq!(starts.len(), 1, "one tier path policy: {prefix}");
        let mut closed = false;
        for line in &lines[starts[0]..] {
            policy.push_str(line);
            if line.trim_end_matches(['\r', '\n']) == "}" {
                closed = true;
                break;
            }
        }
        assert!(closed, "closed tier path policy: {prefix}");
        policy.push('\n');
    }
    let policy_out = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo output directory"));
    fs::write(policy_out.join("tier_path.rs"), policy).expect("write tier path include");

    println!("cargo:rerun-if-changed=../storage/vfs/src/lib.rs");
    let vfs = fs::read_to_string(package.join("../storage/vfs/src/lib.rs"))
        .expect("read production mount resolver");
    let lines: Vec<_> = vfs.split_inclusive('\n').collect();
    let mut resolver = String::new();
    let route: Vec<_> = lines.iter().enumerate()
        .filter(|(_, line)| line.starts_with("pub struct CloseRoute(")).collect();
    assert_eq!(route.len(), 1, "one close route");
    let (route_index, route_line) = route[0];
    assert!(lines[route_index - 1].starts_with("#[derive("), "keep route traits");
    resolver.push_str(lines[route_index - 1]);
    resolver.push_str(route_line);
    for prefix in ["impl CloseRoute {", "pub struct Resolved<", "pub struct MountTable {", "pub struct MountReservation<", "impl MountReservation<'_> {", "impl MountTable {"] {
        let starts: Vec<_> = lines.iter().enumerate()
            .filter(|(_, line)| line.starts_with(prefix)).map(|(i, _)| i).collect();
        assert_eq!(starts.len(), 1, "one resolver block: {prefix}");
        let mut closed = false;
        for line in &lines[starts[0]..] {
            resolver.push_str(line);
            if line.trim_end_matches(['\r', '\n']) == "}" {
                closed = true;
                break;
            }
        }
        assert!(closed, "closed resolver block: {prefix}");
        resolver.push('\n');
    }
    fs::write(policy_out.join("mount_resolve.rs"), resolver).expect("write mount resolver include");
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

    // Compile the real static-label formatter with the real capability bits.
    println!("cargo:rerun-if-changed=../kernel/src/syscall.rs");
    let syscall = fs::read_to_string(package.join("../kernel/src/syscall.rs"))
        .expect("read production capability bits");
    let mut caps = String::new();
    for prefix in ["pub const CAP_CONSOLE_WRITE:", "pub const CAP_CONSOLE_READ:"] {
        let constants: Vec<_> = syscall.split_inclusive('\n')
            .filter(|line| line.starts_with(prefix)).collect();
        assert_eq!(constants.len(), 1, "one capability bit: {prefix}");
        caps.push_str(constants[0]);
    }
    let lines: Vec<_> = source.split_inclusive('\n').collect();
    let starts: Vec<_> = lines.iter().enumerate()
        .filter(|(_, line)| line.starts_with("fn cap_names("))
        .map(|(i, _)| i).collect();
    assert_eq!(starts.len(), 1, "one capability-name formatter");
    let mut closed = false;
    for line in &lines[starts[0]..] {
        caps.push_str(line);
        if line.trim_end_matches(['\r', '\n']) == "}" {
            closed = true;
            break;
        }
    }
    assert!(closed, "closed capability-name formatter");
    let caps_out = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo output directory"));
    fs::write(caps_out.join("shell_caps.rs"), caps).expect("write capability-name include");
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo output directory"));
    fs::write(out.join("shell_read_line.rs"), reader).expect("write shell reader include");

    // Build the real cat wrapper, loop and error messages against scripted
    // host file operations. No runtime compiler or copied read loop is needed.
    println!("cargo:rerun-if-changed=../kernel/src/filecmd.rs");
    let filecmd = fs::read_to_string(package.join("../kernel/src/filecmd.rs"))
        .expect("read production file commands");
    let lines: Vec<_> = filecmd.split_inclusive('\n').collect();
    let mut cat = String::new();
    for prefix in ["pub const MAX_CAT_BYTES:", "const CHUNK:"] {
        let matches: Vec<_> = lines.iter().filter(|line| line.starts_with(prefix)).collect();
        assert_eq!(matches.len(), 1, "one cat constant: {prefix}");
        cat.push_str(matches[0]);
    }
    for prefix in [
        "pub enum FileCmdError {",
        "impl FileCmdError {",
        "pub struct CatOut {",
        "fn map_open_error(",
        "fn map_io_error(",
        "fn map_create_error(",
        "pub(crate) fn map_remove_error(",
        "pub fn cat(",
        "fn cat_with_reserve(",
    ] {
        let starts: Vec<_> = lines.iter().enumerate()
            .filter(|(_, line)| line.starts_with(prefix)).map(|(i, _)| i).collect();
        assert_eq!(starts.len(), 1, "one cat block: {prefix}");
        let start = starts[0];
        if prefix == "pub enum FileCmdError {" {
            let derive = lines[start - 1];
            assert!(derive.starts_with("#[derive("), "keep the production error traits");
            cat.push_str(derive);
        }
        let mut closed = false;
        for line in &lines[start..] {
            cat.push_str(line);
            if line.trim_end_matches(['\r', '\n']) == "}" {
                closed = true;
                break;
            }
        }
        assert!(closed, "closed cat block: {prefix}");
        cat.push('\n');
    }
    fs::write(out.join("filecmd_cat.rs"), cat).expect("write cat include");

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

    // Compile the actual bounded parser and launch admission/dispatch, with
    // callbacks standing in for process execution in the host tests.
    let mut launch = String::new();
    for prefix in ["pub(crate) const WORDS_MAX:", "const LAUNCH_ARGS_MAX:"] {
        let lines: Vec<_> = source.lines().filter(|line| line.starts_with(prefix)).collect();
        assert_eq!(lines.len(), 1, "one shell launch constant: {prefix}");
        launch.push_str(lines[0]);
        launch.push('\n');
    }
    for prefix in [
        "enum LaunchKind {",
        "enum LaunchError {",
        "fn dispatch_launch<",
        "pub(crate) struct Words<",
        "impl<'a> Words<'a> {",
        "impl<'a> Iterator for Words<'a> {",
    ] {
        let mut found = 0;
        let mut active = false;
        let mut closed = false;
        for line in source.split_inclusive('\n') {
            let text = line.trim_end_matches(['\r', '\n']);
            if text.starts_with(prefix) {
                found += 1;
                assert!(!active && !closed, "unique shell launch block: {prefix}");
                active = true;
            }
            if active {
                launch.push_str(line);
                if text == "}" {
                    active = false;
                    closed = true;
                }
            }
        }
        assert_eq!(found, 1, "one shell launch block: {prefix}");
        assert!(closed && !active, "closed shell launch block: {prefix}");
        launch.push('\n');
    }
    fs::write(out.join("shell_launch.rs"), launch).expect("write shell launch include");

}

// Presentation core plus `begin`. `present_with_notice` stays one copy.
fn write_fallback_present_fixture(package: &PathBuf) {
    println!("cargo:rerun-if-changed=../kernel/src/input/fb.rs");
    let source = fs::read_to_string(package.join("../kernel/src/input/fb.rs"))
        .expect("read real fallback presenter");
    let lines: Vec<_> = source.split_inclusive('\n').collect();
    let mut fixture = String::new();
    for prefix in [
        "struct Cons {",
        "pub struct PresentationTimings {",
        "struct ConsCell(",
        "fn offscreen_buffer(",
        "enum Blit {",
        "struct NoticeCell(",
        "fn present_with_notice(",
        "pub fn begin(",
    ] {
        let starts: Vec<_> = lines.iter().enumerate()
            .filter(|(_, line)| line.starts_with(prefix)).map(|(i, _)| i).collect();
        assert_eq!(starts.len(), 1, "one fallback block: {prefix}");
        let mut closed = false;
        for line in &lines[starts[0]..] {
            fixture.push_str(line);
            if line.trim_end_matches(['\r', '\n']) == "}" {
                closed = true;
                break;
            }
        }
        assert!(closed, "closed fallback block: {prefix}");
        fixture.push('\n');
    }
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo output directory"));
    fs::write(out.join("fallback_present.rs"), fixture).expect("write fallback presenter include");
}

// Aux ring, arm_shell discard, and the not-ready poll/drain returns.
// `service` and `in_u8` stay out: those bodies are x86 `asm!`.
//
// `init` is the only reader of these four fields, and this fixture does not
// copy `init`. A struct-literal write is not a read, so the lines stay out.
fn i8042_fail_keeps_driver_field(line: &str) -> bool {
    let trimmed = line.trim_start();
    !trimmed.starts_with("controller_isolated:")
        && !trimmed.starts_with("post_unmask_fault:")
        && !trimmed.starts_with("iface:")
        && !trimmed.starts_with("ack:")
}

fn write_i8042_fail_fixture(package: &PathBuf) {
    println!("cargo:rerun-if-changed=../kernel/src/input/i8042.rs");
    let source = fs::read_to_string(package.join("../kernel/src/input/i8042.rs"))
        .expect("read production i8042 driver");
    let lines: Vec<_> = source.split_inclusive('\n').collect();
    let mut fixture = String::new();
    for prefix in [
        "const DATA: u16 = 0x60;",
        "const STATUS: u16 = 0x64;",
        "const SERVICE_BUDGET: u32 = 16;",
        "static KBD_BYTES: AtomicU32 = AtomicU32::new(0);",
        "const AUX_QUEUE_CAPACITY: usize = 64;",
        "static AUX_BUF:",
        "static AUX_READ: AtomicUsize = AtomicUsize::new(0);",
        "static AUX_WRITE: AtomicUsize = AtomicUsize::new(0);",
        "static AUX_DROPPED: AtomicU32 = AtomicU32::new(0);",
        "static MOUSE_IRQS: AtomicU32 = AtomicU32::new(0);",
        "struct DriverCell(UnsafeCell<Driver>);",
    ] {
        let hits: Vec<_> = lines.iter().filter(|line| line.starts_with(prefix)).collect();
        assert_eq!(hits.len(), 1, "one i8042 line: {prefix}");
        fixture.push_str(hits[0]);
    }
    let resync: Vec<_> = lines
        .iter()
        .enumerate()
        .filter(|(_, line)| line.starts_with("static AUX_RESYNC:"))
        .map(|(index, _)| index)
        .collect();
    assert_eq!(resync.len(), 1, "one aux resync static");
    fixture.push_str(lines[resync[0]]);
    fixture.push_str(lines[resync[0] + 1]);
    assert!(
        lines[resync[0] + 1].contains("];"),
        "aux resync static is two lines"
    );
    let sync_impl: Vec<_> = lines
        .iter()
        .enumerate()
        .filter(|(_, line)| line.starts_with("unsafe impl Sync for DriverCell {}"))
        .map(|(index, _)| index)
        .collect();
    assert_eq!(sync_impl.len(), 1, "one driver cell sync impl");
    let mut comment = sync_impl[0];
    while comment > 0 && lines[comment - 1].starts_with("//") {
        comment -= 1;
    }
    for line in &lines[comment..=sync_impl[0]] {
        fixture.push_str(line);
    }
    let driver: Vec<_> = lines
        .iter()
        .enumerate()
        .filter(|(_, line)| line.starts_with("static DRIVER:"))
        .map(|(index, _)| index)
        .collect();
    assert_eq!(driver.len(), 1, "one driver static");
    let mut closed = false;
    for line in &lines[driver[0]..] {
        if !i8042_fail_keeps_driver_field(line) {
            continue;
        }
        fixture.push_str(line);
        if line.trim_end_matches(['\r', '\n']) == "}));" {
            closed = true;
            break;
        }
    }
    assert!(closed, "closed driver static");
    fixture.push('\n');
    for prefix in [
        "struct Driver {",
        "pub struct Probe {",
        "pub struct MouseStats {",
        "fn driver() ->",
        "pub fn probe() ->",
        "pub fn mouse_stats() ->",
        "pub fn arm_shell() {",
        "pub fn poll_shell_byte() -> Option<u8> {",
        "pub fn drain_input_events<",
        "fn aux_push(byte: u8) {",
        "fn aux_pop() -> Option<(u8, bool)> {",
        "fn aux_clear() {",
        "fn discard_output(limit: u32) {",
        "fn discard_keyboard_output(limit: u32) {",
    ] {
        let starts: Vec<_> = lines
            .iter()
            .enumerate()
            .filter(|(_, line)| line.starts_with(prefix))
            .map(|(index, _)| index)
            .collect();
        assert_eq!(starts.len(), 1, "one i8042 block: {prefix}");
        let mut closed = false;
        for line in &lines[starts[0]..] {
            if prefix == "struct Driver {" && !i8042_fail_keeps_driver_field(line) {
                continue;
            }
            fixture.push_str(line);
            if line.trim_end_matches(['\r', '\n']) == "}" {
                closed = true;
                break;
            }
        }
        assert!(closed, "closed i8042 block: {prefix}");
        fixture.push('\n');
    }
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo output directory"));
    fs::write(out.join("i8042_fail.rs"), fixture).expect("write i8042 fail include");
}

// Compile the original standalone root walker with the host coverage shim.
fn write_acpi_xsdt_fixture(package: &PathBuf) {
    println!("cargo:rerun-if-changed=../kernel/src/acpi/mod.rs");
    let source = fs::read_to_string(package.join("../kernel/src/acpi/mod.rs"))
        .expect("read production ACPI root walker");
    let lines: Vec<_> = source.split_inclusive('\n').collect();
    let mut fixture = String::new();
    for prefix in [
        "pub struct AcpiHeader {",
        "fn parse_xsdt(",
        "fn mapped_firmware_slice(",
        "fn parse_checked_xsdt(",
    ] {
        let starts: Vec<_> = lines.iter().enumerate().filter(|(_, line)| line.starts_with(prefix))
            .map(|(index, _)| index).collect();
        assert_eq!(starts.len(), 1, "one ACPI block: {prefix}");
        let index = starts[0];
        if prefix.starts_with("pub struct") {
            assert!(lines[index - 1].starts_with("#[derive("));
            assert!(lines[index - 2].starts_with("#[repr("));
            fixture.push_str(lines[index - 2]);
            fixture.push_str(lines[index - 1]);
        }
        let mut closed = false;
        for line in &lines[index..] {
            fixture.push_str(line);
            if line.trim_end_matches(['\r', '\n']) == "}" { closed = true; break; }
        }
        assert!(closed, "closed ACPI block: {prefix}");
        fixture.push('\n');
    }
    // Expose the exact nested production walker for injected reservation tests.
    // Its body stays verbatim; the held standalone parser needs no companion.
    let starts: Vec<_> = lines.iter().enumerate()
        .filter(|(_, line)| line.starts_with("    fn walk_root_with_reserve("))
        .map(|(index, _)| index).collect();
    assert_eq!(starts.len(), 1, "one nested ACPI root walker");
    let mut closed = false;
    for line in &lines[starts[0]..] {
        fixture.push_str(line);
        if line.trim_end_matches(['\r', '\n']) == "    }" { closed = true; break; }
    }
    assert!(closed, "closed nested ACPI root walker");
    fixture.push('\n');
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo output directory"));
    fs::write(out.join("acpi_xsdt.rs"), fixture).expect("write ACPI root fixture");
}

// Compile the production persistent-mount transaction into the host fixture.
// Only the lock primitive is supplied by the host; ownership, admission,
// publication and restoration are copied verbatim from the kernel source.
fn write_fileio_mount_fixture(package: &PathBuf) {
    println!("cargo:rerun-if-changed=../kernel/src/fileio.rs");
    let source = fs::read_to_string(package.join("../kernel/src/fileio.rs"))
        .expect("read persistent mount admission");
    let lines: Vec<_> = source.split_inclusive('\n').collect();
    let mut fixture = String::new();
    for prefix in ["pub const MAX_OPEN_FILES:", "const MAX_STORED_PATH:"] {
        let found: Vec<_> = lines.iter().filter(|line| line.starts_with(prefix)).collect();
        assert_eq!(found.len(), 1, "one mount fixture constant: {prefix}");
        fixture.push_str(found[0]);
    }
    for prefix in [
        "struct OpenEntry {", "struct FileState {", "impl FileState {",
        "static FS:", "pub fn install_mount(", "pub fn add_mount(",
        "pub enum AddMountError<", "struct PersistentMountLease {",
        "impl PersistentMountLease {", "impl Drop for PersistentMountLease {",
        "pub fn add_mount_with<", "fn add_mount_with_admission<",
        "pub fn mount_installed(",
    ] {
        let starts: Vec<_> = lines.iter().enumerate()
            .filter(|(_, line)| line.starts_with(prefix)).map(|(i, _)| i).collect();
        assert_eq!(starts.len(), 1, "one persistent mount block: {prefix}");
        let start = starts[0];
        if prefix == "struct OpenEntry {" || prefix == "pub enum AddMountError<" {
            assert!(lines[start - 1].starts_with("#[derive("), "keep production traits");
            fixture.push_str(lines[start - 1]);
        }
        let end = if prefix == "static FS:" { ");" } else { "}" };
        let mut closed = false;
        for line in &lines[start..] {
            fixture.push_str(line);
            if line.trim_end_matches(['\r', '\n']) == end {
                closed = true;
                break;
            }
        }
        assert!(closed, "closed persistent mount block: {prefix}");
        fixture.push('\n');
    }
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo output directory"));
    fs::write(out.join("fileio_mount_admission.rs"), fixture)
        .expect("write persistent mount include");
}

// Decode the actual emitted AP entry bytes in host tests, without executing
// any of the privileged instructions or fixed-address memory accesses.
fn write_ap_trampoline_fixture(package: &PathBuf) {
    println!("cargo:rerun-if-changed=../kernel/src/arch/x86_64/ap_trampoline.rs");
    let source = fs::read_to_string(package.join("../kernel/src/arch/x86_64/ap_trampoline.rs"))
        .expect("read AP trampoline");
    let mut fixture = String::new();
    for line in source.lines().filter(|line| line.starts_with("pub const TRAMPOLINE_LEN:")) {
        fixture.push_str(line);
        fixture.push('\n');
    }
    assert_eq!(fixture.lines().count(), 1, "one production trampoline length");
    let start = source.find("const TRAMPOLINE: [u8; TRAMPOLINE_LEN] = {").expect("trampoline bytes");
    let end = start + source[start..].find("\n};").expect("trampoline end") + 3;
    fixture.push_str(&source[start..end]);
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo output directory"));
    fs::write(out.join("ap_trampoline_bytes.rs"), fixture).expect("write AP trampoline fixture");
}

// Include the exact production BAR retirement policy and walk validator in host tests.
fn write_bar_retire_policy_fixture(package: &PathBuf) {
    println!("cargo:rerun-if-changed=../kernel/src/hardware/pci.rs");
    let source = fs::read_to_string(package.join("../kernel/src/hardware/pci.rs"))
        .expect("read BAR retirement policy");
    let lines: Vec<_> = source.split_inclusive('\n').collect();
    let starts: Vec<_> = lines
        .iter()
        .enumerate()
        .filter(|(_, line)| line.starts_with("mod bar_retire_policy {"))
        .map(|(index, _)| index)
        .collect();
    assert_eq!(starts.len(), 1, "one production BAR policy module");
    let mut policy = String::new();
    let mut closed = false;
    for line in &lines[starts[0]..] {
        policy.push_str(line);
        if line.trim_end_matches(['\r', '\n']) == "}" {
            closed = true;
            break;
        }
    }
    assert!(closed, "closed production BAR policy module");
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo output directory"));
    fs::write(out.join("bar_retire_policy.rs"), policy).expect("write BAR policy include");
}
