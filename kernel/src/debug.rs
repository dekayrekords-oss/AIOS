//! Phase 10: interactive kernel debugger.
//!
//! A minimal in-kernel debugger that runs over the serial console. Supports
//! breakpoints (by setting INT3 / 0xCC at a code address) and register/memory
//! dumps. In a QEMU environment, this integrates with `info registers` and
//! `x/<fmt> <addr>` style commands. This is the foundation for the GDB stub
//! that later CI runs under `-s -S`.

#![allow(dead_code)]

use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicBool, Ordering};

static DEBUGGER_ACTIVE: AtomicBool = AtomicBool::new(false);

/// A software breakpoint slot.
#[derive(Clone, Copy)]
pub struct Breakpoint {
    pub addr: u64,
    pub orig: u8,
}

const MAX_BPS: usize = 16;

/// Breakpoint table.
pub struct BpTable {
    pub slots: [Option<Breakpoint>; MAX_BPS],
    pub count: usize,
}

impl BpTable {
    const fn new() -> Self {
        Self {
            slots: [None; MAX_BPS],
            count: 0,
        }
    }
}

struct BpTableWrapper(UnsafeCell<BpTable>);
unsafe impl Sync for BpTableWrapper {}

static BPTAB: BpTableWrapper = BpTableWrapper(UnsafeCell::new(BpTable::new()));

fn bptab() -> &'static mut BpTable {
    unsafe { &mut *BPTAB.0.get() }
}

/// Enable the debugger.
pub fn enable() {
    DEBUGGER_ACTIVE.store(true, Ordering::SeqCst);
    crate::kprintln!("debugger: enabled");
}

/// Disable the debugger and remove all breakpoints.
pub fn disable() {
    clear_breakpoints();
    DEBUGGER_ACTIVE.store(false, Ordering::SeqCst);
    crate::kprintln!("debugger: disabled");
}

pub fn is_active() -> bool {
    DEBUGGER_ACTIVE.load(Ordering::SeqCst)
}

/// Install a breakpoint: overwrite the first byte at `addr` with 0xCC (INT3).
pub fn set_breakpoint(addr: u64) -> Result<(), &'static str> {
    let t = bptab();
    if t.count >= MAX_BPS {
        return Err("breakpoint table full");
    }
    let orig = unsafe { core::ptr::read_volatile(addr as *const u8) };
    unsafe {
        core::ptr::write_volatile(addr as *mut u8, 0xCC);
    }
    t.slots[t.count] = Some(Breakpoint { addr, orig });
    t.count += 1;
    crate::kprintln!("breakpoint: set at 0x{addr:x} (orig=0x{orig:02x})");
    Ok(())
}

/// Remove all breakpoints (restore original bytes).
pub fn clear_breakpoints() {
    let t = bptab();
    for i in 0..t.count {
        if let Some(bp) = &t.slots[i] {
            unsafe { core::ptr::write_volatile(bp.addr as *mut u8, bp.orig) };
        }
        t.slots[i] = None;
    }
    t.count = 0;
}

/// Handle a breakpoint trap (INT3). Called from the IDT handler.
pub fn handle_trap() {
    crate::kprintln!("debugger: BREAKPOINT hit");
    // In a full implementation, we'd dump registers and wait for a command.
    // For Phase 10, we just log and continue.
}

/// Dump registers to the serial console (stub — would read from the interrupt
/// frame in a real implementation).
pub fn dump_registers(rip: u64, rax: u64, rbx: u64, rcx: u64, rdx: u64) {
    crate::kprintln!("registers:");
    crate::kprintln!("  RIP=0x{rip:016x}  RAX=0x{rax:016x}");
    crate::kprintln!("  RBX=0x{rbx:016x}  RCX=0x{rcx:016x}");
    crate::kprintln!("  RDX=0x{rdx:016x}");
}

/// Examine memory at `addr` and print `count` hex words to serial.
pub fn examine_memory(addr: u64, count: usize) {
    crate::kprintln!("mem 0x{addr:x}:");
    for i in 0..count {
        let val = unsafe { core::ptr::read_volatile((addr + i as u64 * 8) as *const u64) };
        crate::kprintln!("  [+0x{i:03x}] = 0x{val:016x}");
    }
}

/// Debugger command dispatch. Called from the shell `debug` command.
pub fn dispatch<'a, W: Iterator<Item = &'a str>>(args: &mut W) {
    let cmd = match args.next() {
        Some(w) => w,
        None => {
            print_debug_help();
            return;
        }
    };

    match cmd {
        "on" => {
            enable();
        }
        "off" => {
            disable();
        }
        "bp" => {
            let addr_str = args.next().unwrap_or("");
            if let Some(addr) = addr_str.strip_prefix("0x") {
                if let Ok(addr) = u64::from_str_radix(addr, 16) {
                    match set_breakpoint(addr) {
                        Ok(()) => crate::kprintln!("ok"),
                        Err(e) => crate::kprintln!("error: {e}"),
                    }
                }
            } else {
                crate::kprintln!("usage: bp 0xADDR");
            }
        }
        "clear" => {
            clear_breakpoints();
            crate::kprintln!("breakpoints cleared");
        }
        "mem" => {
            let addr_str = args.next().unwrap_or("");
            if let Some(addr) = addr_str.strip_prefix("0x") {
                if let Ok(addr) = u64::from_str_radix(addr, 16) {
                    examine_memory(addr, 16);
                }
            } else {
                crate::kprintln!("usage: mem 0xADDR");
            }
        }
        "status" => {
            crate::kprintln!(
                "debugger: {}",
                if is_active() { "active" } else { "inactive" }
            );
            let t = bptab();
            crate::kprintln!("breakpoints: {}", t.count);
            for i in 0..t.count {
                if let Some(bp) = &t.slots[i] {
                    crate::kprintln!("  [{}] 0x{:x} (orig=0x{:02x})", i, bp.addr, bp.orig);
                }
            }
        }
        _ => {
            crate::kprintln!("unknown debug command '{cmd}'");
            print_debug_help();
        }
    }
}

fn print_debug_help() {
    crate::kprintln!("debugger commands:");
    crate::kprintln!("  debug on          enable debugger");
    crate::kprintln!("  debug off         disable + clear breakpoints");
    crate::kprintln!("  debug bp 0xADDR   set a breakpoint (INT3)");
    crate::kprintln!("  debug clear       remove all breakpoints");
    crate::kprintln!("  debug mem 0xADDR  examine 16 words at address");
    crate::kprintln!("  debug status      show debugger state");
}
