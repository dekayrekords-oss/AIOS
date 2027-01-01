//! Source guards for the syscall 43-46 kernel glue (Stage C).
//!
//! `kernel/src/thread_kernel.rs` runs one call as G0 (identity), no guard
//! (pin, one user copy), G1 (walk and trap), then G2 only to commit a
//! `NoFrame` rollback. These guards pin that order in the source, and pin
//! `kernel/src/syscall.rs`: the Stage A-C bytes plus exactly one arm, the
//! Stage D route of 43-46 to the glue, inserted just before `other =>`.
//!
//! Only `std` and `include_*!` paths relative to this file are used, so the
//! file also compiles on its own with `rustc --test`.

const GLUE: &str = include_str!("../../kernel/src/thread_kernel.rs");
const SYSCALL: &[u8] = include_bytes!("../../kernel/src/syscall.rs");
const SYSCALL_SHA256: &str = "664584e012c20b474ad70706ec9ea8972a90ceca60bd39062d6bea5e5f69550b";
/// `kernel/src/syscall.rs` as Stages A-C reviewed it, before the Stage D arm.
const BASE_SHA256: &str = "4b2c06874ea45263d15e786ec5c2d1ad5547b528ed30dc6507620136ad7972da";
const ARM_FIRST: &str = "        // Thread syscalls 43-46 (spawn, exit, self, set TLS). The whole saved\n";
const OTHER_ARM: &str = "        other => {\n";

/// The text from `start` up to, not including, the next `end`.
fn between<'a>(source: &'a str, start: &str, end: &str) -> &'a str {
    let at = source
        .find(start)
        .unwrap_or_else(|| panic!("missing `{start}`"));
    let rest = &source[at..];
    let stop = rest
        .find(end)
        .unwrap_or_else(|| panic!("missing `{end}` after `{start}`"));
    &rest[..stop]
}

/// Offset of `needle`, which must occur exactly once in `text`.
fn once(text: &str, needle: &str) -> usize {
    assert_eq!(text.matches(needle).count(), 1, "`{needle}` must appear exactly once");
    text.find(needle).unwrap_or(0)
}

fn run_body() -> &'static str {
    between(GLUE, "pub fn run<K: Kernel>", "\npub fn call<")
}

const K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

fn sha256(data: &[u8]) -> [u8; 32] {
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
    ];
    let mut message = data.to_vec();
    let bits = (data.len() as u64).wrapping_mul(8);
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend_from_slice(&bits.to_be_bytes());
    for chunk in message.chunks_exact(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([chunk[4 * i], chunk[4 * i + 1], chunk[4 * i + 2], chunk[4 * i + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ (!e & g);
            let t1 = hh.wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (word, add) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *word = word.wrapping_add(add);
        }
    }
    let mut out = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        out[4 * i..4 * i + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[test]
fn test_glue_copies_before_guard_and_walks_under_guard() {
    let run = run_body();
    let g0 = once(run, "let mut g0 = k.lock();");
    let g0_end = once(run, "K::identity(&mut g0)\n    };");
    let pin = once(run, "k.pin(who.pid)");
    let copy = once(run, "fetch(frame, &mut Copier(&mut *k), &mut scratch)");
    let g1 = once(run, "let mut g1 = k.lock();");
    let walk = once(run, "Pinned { kernel: &*k, pin: pin.as_ref() }");
    let trap = once(run, "table.trap(who, frame, fetched, &scratch, &walk)");
    let g1_end = once(run, "drop(g1);");
    // Stage E1: the one copy comes before the pin (a copy that faults must
    // not leave the address space pinned).
    assert!(
        g0 < g0_end && g0_end < copy && copy < pin && pin < g1 && g1 < walk && walk < trap && trap < g1_end,
        "order must be G0, the one copy, pin, G1, walk, trap, release"
    );
    assert_eq!(run[g0_end..g1].matches("k.lock()").count(), 0, "no guard between G0 and G1");
    // The only user copy and the only page walk in the file. Stage E0: the
    // walk is `walk_user_page` (every level checked) over `vmm::read_entry`.
    for (needle, count) in [("copy_from_user(", 1), ("vmm::read_entry", 1), ("walk_user_page(", 2), ("vmm::walk(", 0), ("fetch(", 1), (".copy(", 1)] {
        assert_eq!(GLUE.matches(needle).count(), count, "`{needle}` count");
    }
}

#[test]
fn test_glue_releases_guard_before_exit_current() {
    let run = run_body();
    let g1_end = once(run, "drop(g1);");
    let exit = once(run, "Done::Exit(code)");
    let tail = &run[g1_end..exit];
    assert_eq!(
        tail.matches("k.lock()").count(),
        tail.matches("drop(g2);").count(),
        "every guard after G1 is released before the exit is reported"
    );
    once(run, "drop(pin);\n            Done::Exit(code)");
    once(GLUE, "Done::Exit(code) => k.exit(code)");
    once(GLUE, "k.exit(");
    once(GLUE, "exit_current(");
    once(GLUE, "crate::arch::leave_syscall_window();\n            proc::exit_current(code)");
}

/// Stage E5b: the one commit takes `Mapped` only when G2 found a mapped
/// stack, walked the control word again and `g2_prepare_spawn` accepted;
/// otherwise `MapFailed` after a refused map, else `NoFrame`.
#[test]
fn test_glue_commits_mapped_only_after_checked_alloc() {
    let run = run_body();
    once(GLUE, ".commit(");
    once(run, ".commit(who.pid, reservation, allocation)");
    assert_eq!(GLUE.matches("Allocation::").count(), 3, "Mapped, MapFailed, NoFrame");
    let g2 = once(run, "let mut g2 = k.lock();");
    let stack = once(run, "(Some(plan), Stack::FreshMapped(_) | Stack::Reused(_)) => {");
    let rewalk = once(run, "control_maps(k.leaf(p, va & !(PAGE_BYTES as u64 - 1)), va, phys)");
    let ready = once(run, "K::g2_prepare_spawn(&mut g2, who, plan.start, control_ok)");
    let mapped = once(run, "(Some(_), _) => Allocation::Mapped,");
    let failed = once(run, "(None, Stack::MapFailed(_)) => Allocation::MapFailed,");
    let noframe = once(run, "(None, _) => Allocation::NoFrame,");
    let commit = once(run, ".commit(who.pid, reservation, allocation)");
    let g2_end = once(run, "drop(g2);");
    assert!(g2 < stack && stack < rewalk && rewalk < ready && ready < mapped && mapped < failed
        && failed < noframe && noframe < commit && commit < g2_end, "checked, then Mapped, in one G2");
    for banned in ["pmm", "alloc_frame", "UserStack", ".r9"] {
        assert!(!GLUE.contains(banned), "the glue must not name `{banned}`");
    }
}

#[test]
fn test_syscall_rs_unchanged_hash() {
    assert_eq!(
        hex(&sha256(b"abc")),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    assert_eq!(hex(&sha256(SYSCALL)), SYSCALL_SHA256, "kernel/src/syscall.rs changed");
    // Take the one Stage D arm out again: what is left is the reviewed file.
    let text = std::str::from_utf8(SYSCALL).expect("utf-8 source");
    let arm = once(text, ARM_FIRST);
    let other = once(text, OTHER_ARM);
    assert!(arm < other, "the thread arm sits just before `other =>`");
    let base = [&SYSCALL[..arm], &SYSCALL[other..]].concat();
    assert_eq!(hex(&sha256(&base)), BASE_SHA256, "only the thread arm was added");
    assert_eq!(text[arm..other].lines().count(), 8, "the thread arm is 8 lines");
}
