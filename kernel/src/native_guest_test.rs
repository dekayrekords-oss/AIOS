//! Opt-in guest case: the native C and C++ apps built by `sdk/native/build.sh`.
//!
//! Compiled only under `cfg(meow_native_image)`, which `kernel/build.rs` sets
//! when both `kernel/embedded/native/meow_c` and `.../meow_cpp` exist. Each app
//! runs once as an ordinary user process through `proc::run`, the same path the
//! shell's `run` command uses. The kernel brackets the run with its own lines,
//! so a verifier can tell the app's output (raw user bytes, printed between the
//! brackets) from anything else on the console, and reports the exit code that
//! `proc::run` returned. A case passes only on exit code 0; the success marker
//! itself is checked by the host-side verifier, not here.

const APPS: [(&str, &str); 2] = [("meow_c", "native.meow_c"), ("meow_cpp", "native.meow_cpp")];

pub(super) fn run_all(passed: &mut u32, failed: &mut u32, _skipped: &mut u32) {
    for (name, test) in APPS {
        crate::kprintln!("[TEST:BEGIN] {test}");
        let len = crate::embedded::find(name).map_or(0, |b| b.len());
        crate::kprintln!("NATIVE_BEGIN name={name} len={len}");
        match crate::proc::run(name, &[]) {
            Ok(code) => {
                crate::kprintln!("NATIVE_EXIT name={name} code={code}");
                if code == 0 {
                    crate::kprintln!("[TEST:PASS] {test} exit=0");
                    *passed += 1;
                } else {
                    crate::kprintln!("[TEST:FAIL] {test} reason=\"exit {code}\"");
                    *failed += 1;
                }
            }
            Err(e) => {
                crate::kprintln!("NATIVE_EXIT name={name} error=\"{e}\"");
                crate::kprintln!("[TEST:FAIL] {test} reason=\"{e}\"");
                *failed += 1;
            }
        }
    }
}
