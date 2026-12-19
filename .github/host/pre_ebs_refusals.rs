// BOOT-HALT-REFUSALS host harness: real halt gates from main.rs -- three
// before ExitBootServices and the post-exit final-map cutover (EBS C4).
// Static-only host fixture. The workflow extracts verbatim:
//   memory.rs  : MAX_DESCRIPTORS, PAGE_SIZE, CaptureError, MemoryDb + methods,
//                is_usable / is_acpi_reclaim / descriptor_end, plus the
//                one-shot install/installed publication pair
//   mm/vmm.rs  : IMAGE_BASE / IMAGE_SIZE, kernel_image, capture_kernel_image
//   mm/pmm.rs  : MIB, is_pool_owned, build_regions, bitmap_words, alloc_bitmap
//   main.rs    : the four if/match gates, kept verbatim inside whole host
//                wrapper functions emitted by the workflow
// Only UEFI/device seams and the divergent halt sink are stubbed. No copied
// capacity, classifier, sizing or halt-decision logic; no lint-suppression
// attributes; no cfg hiding and no test deletion.

use std::cell::{Cell, RefCell};

#[derive(Clone, Copy)]
pub struct Handle;
pub struct OpenErr;
pub struct AllocErr;

pub mod uefi {
    // Production `uefi` 0.33 defines MemoryType as a transparent struct with
    // ALL_CAPS associated constants, not enum variants. Mirroring that shape
    // keeps the verbatim extracted `MemoryType::LOADER_DATA` uses and the
    // `matches!` const patterns compiling with no non_camel_case_types warning.
    // These constants are the real production API, not aliases bolted onto an
    // enum to dodge a lint.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct MemoryType(u32);
    impl MemoryType {
        pub const RESERVED: Self = Self(0);
        pub const LOADER_CODE: Self = Self(1);
        pub const LOADER_DATA: Self = Self(2);
        pub const BOOT_SERVICES_CODE: Self = Self(3);
        pub const BOOT_SERVICES_DATA: Self = Self(4);
        pub const RUNTIME_SERVICES_DATA: Self = Self(6);
        pub const CONVENTIONAL: Self = Self(7);
        pub const ACPI_RECLAIM: Self = Self(9);
        pub const ACPI_NON_VOLATILE: Self = Self(10);
    }
    impl Default for MemoryType {
        fn default() -> Self {
            MemoryType::RESERVED
        }
    }
    #[derive(Debug)]
    pub struct Status(pub u64);

    pub mod boot {
        pub use super::MemoryType;
        use crate::{
            AllocErr, Handle, MapErr, MemoryMapOwned, OpenErr, PoolPtr, FW_STATUS, LOADED,
            MAP, POOL_FAIL,
        };

        pub fn image_handle() -> Handle {
            Handle
        }
        pub fn open_protocol_exclusive<T>(
            _handle: Handle,
        ) -> Result<super::proto::loaded_image::LoadedImage, OpenErr> {
            LOADED.with(|l| {
                if l.borrow().fail_open {
                    Err(OpenErr)
                } else {
                    Ok(super::proto::loaded_image::LoadedImage)
                }
            })
        }
        pub fn memory_map(_owner: MemoryType) -> Result<MemoryMapOwned, MapErr> {
            MAP.with(|m| match m.borrow_mut().take() {
                Some(map) => Ok(map),
                None => Err(MapErr(FW_STATUS.get().unwrap_or(0))),
            })
        }
        pub fn allocate_pool(_ty: MemoryType, byte_len: usize) -> Result<PoolPtr, AllocErr> {
            if POOL_FAIL.with(|f| f.get()) {
                return Err(AllocErr);
            }
            let mut words = Vec::new();
            words.resize(byte_len.div_ceil(8), 0u64);
            Ok(PoolPtr::new(words))
        }
    }

    pub mod proto {
        pub mod loaded_image {
            use crate::LOADED;
            pub struct LoadedImage;
            impl LoadedImage {
                pub fn info(&self) -> (usize, u64) {
                    LOADED.with(|l| {
                        let l = l.borrow();
                        (l.base, l.size)
                    })
                }
            }
        }
    }
}

#[derive(Clone, Copy, Default)]
pub struct MemoryDescriptor {
    pub phys_start: u64,
    pub page_count: u64,
    pub ty: uefi::boot::MemoryType,
}
pub struct MemoryMapOwned {
    descs: Vec<MemoryDescriptor>,
}
impl MemoryMapOwned {
    fn entries(&self) -> core::slice::Iter<'_, MemoryDescriptor> {
        self.descs.iter()
    }
}
pub struct MapErr(u64);
impl MapErr {
    fn status(&self) -> uefi::Status {
        uefi::Status(self.0)
    }
}
pub struct PoolPtr {
    ptr: *mut u8,
}
impl PoolPtr {
    fn new(v: Vec<u64>) -> Self {
        let leaked: &'static mut [u64] = Box::leak(v.into_boxed_slice());
        Self { ptr: leaked.as_mut_ptr().cast::<u8>() }
    }
    pub fn as_ptr(&self) -> *mut u8 {
        self.ptr
    }
}

#[derive(Clone, Copy)]
struct LoadedState {
    fail_open: bool,
    base: usize,
    size: u64,
}
impl Default for LoadedState {
    fn default() -> Self {
        Self { fail_open: false, base: 0, size: 0 }
    }
}

thread_local! {
    static MAP: RefCell<Option<MemoryMapOwned>> = const { RefCell::new(None) };
    static FW_STATUS: Cell<Option<u64>> = const { Cell::new(None) };
    static LOADED: RefCell<LoadedState> = RefCell::new(LoadedState::default());
    static POOL_FAIL: Cell<bool> = const { Cell::new(false) };
    static HALT: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
    static RAW: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
    static INSTALLED: Cell<Option<usize>> = const { Cell::new(None) };
}

// Host sinks for the real divergent / I/O seams. The real `halt_post_exit`
// returns `!` after a raw serial write and an infinite loop; this stand-in
// keeps that signature, records the preformatted message and unwinds so a
// host test can observe the halt decision. Nothing about the decision is
// copied: that lives in the extracted main.rs gate blocks below.
fn halt_post_exit(msg: &[u8]) -> ! {
    HALT.with(|h| h.borrow_mut().extend_from_slice(msg));
    panic!("pre-EBS halt gate taken")
}
fn raw_boot_message(msg: &[u8]) {
    RAW.with(|r| r.borrow_mut().extend_from_slice(msg));
}
pub mod arch {
    pub mod x86_64 {
        pub mod serial {
            use crate::RAW;
            pub fn write_byte(byte: u8) {
                RAW.with(|r| r.borrow_mut().push(byte));
            }
        }
    }
}

pub use crate::uefi::boot::MemoryType;

pub mod memory {
    use super::{uefi, MemoryDescriptor, MemoryMapOwned, MemoryType};
    use super::uefi::boot;
    use core::cell::UnsafeCell;
    use core::mem::MaybeUninit;
    use core::sync::atomic::{AtomicBool, Ordering};
    include!("bf_pre_ebs_memory.rs");
}

pub mod mm {
    pub mod vmm {
        use crate::uefi;
        include!("bf_pre_ebs_vmm.rs");
        pub fn host_reset_extent() {
            IMAGE_BASE.store(0, core::sync::atomic::Ordering::SeqCst);
            IMAGE_SIZE.store(0, core::sync::atomic::Ordering::SeqCst);
        }
    }
    pub mod pmm {
        use super::super::{memory, uefi, INSTALLED};
        use super::super::memory::MemoryDb;
        use std::vec::Vec;
        include!("bf_pre_ebs_pmm.rs");
        pub fn install_bitmap(free: &'static mut [u64]) {
            INSTALLED.set(Some(free.len()));
        }
    }
}

// The four real main.rs gates, kept verbatim inside whole host wrapper
// functions emitted by the workflow ($RUNNER_TEMP/bf_gate_*.rs). Each include
// is an item include of a complete `fn`, not an expression-position include of
// bare `let` statements.
include!("bf_gate_loaded_image.rs");
include!("bf_gate_capture.rs");
include!("bf_gate_bitmap.rs");
include!("bf_gate_final_map.rs");

fn clear_records() {
    HALT.with(|h| h.borrow_mut().clear());
    RAW.with(|r| r.borrow_mut().clear());
    INSTALLED.set(None);
    POOL_FAIL.set(false);
    FW_STATUS.set(None);
    MAP.with(|m| *m.borrow_mut() = None);
}
fn take_halt() -> Vec<u8> {
    HALT.with(|h| std::mem::take(&mut *h.borrow_mut()))
}
fn take_raw() -> Vec<u8> {
    RAW.with(|r| std::mem::take(&mut *r.borrow_mut()))
}
fn take_installed() -> Option<usize> {
    INSTALLED.take()
}
fn set_map(descs: Vec<MemoryDescriptor>) {
    FW_STATUS.set(None);
    MAP.with(|m| *m.borrow_mut() = Some(MemoryMapOwned { descs }));
}
fn set_firmware_map(status: u64) {
    MAP.with(|m| *m.borrow_mut() = None);
    FW_STATUS.set(Some(status));
}
fn desc(base: u64, pages: u64, ty: uefi::boot::MemoryType) -> MemoryDescriptor {
    MemoryDescriptor { phys_start: base, page_count: pages, ty }
}
fn db_with(descs: Vec<MemoryDescriptor>) -> memory::MemoryDb {
    match memory::MemoryDb::from_final_map(&MemoryMapOwned { descs }) {
        Some(db) => db,
        None => panic!("fixture map exceeds capacity"),
    }
}

#[test]
fn loaded_image_gate_halts_on_open_refusal_and_zero_extent_then_publishes_a_valid_one() {
    clear_records();
    mm::vmm::host_reset_extent();
    let msg = b"Memory: ERROR LoadedImage extent unavailable; halting\n";

    LOADED.with(|l| {
        *l.borrow_mut() = LoadedState { fail_open: true, base: 0x20_0000, size: 0x1_0000 }
    });
    assert!(std::panic::catch_unwind(loaded_image_gate).is_err());
    assert_eq!(take_halt(), msg.to_vec());
    assert_eq!(mm::vmm::kernel_image(), None);

    LOADED.with(|l| {
        *l.borrow_mut() = LoadedState { fail_open: false, base: 0, size: 0x1_0000 }
    });
    assert!(std::panic::catch_unwind(loaded_image_gate).is_err());
    assert_eq!(take_halt(), msg.to_vec());
    assert_eq!(mm::vmm::kernel_image(), None);

    LOADED.with(|l| {
        *l.borrow_mut() = LoadedState { fail_open: false, base: 0x20_0000, size: 0 }
    });
    assert!(std::panic::catch_unwind(loaded_image_gate).is_err());
    assert_eq!(take_halt(), msg.to_vec());
    assert_eq!(mm::vmm::kernel_image(), None);

    LOADED.with(|l| {
        *l.borrow_mut() = LoadedState { fail_open: false, base: 0x20_0000, size: 0x1_0000 }
    });
    loaded_image_gate();
    assert_eq!(mm::vmm::kernel_image(), Some((0x20_0000, 0x1_0000)));
    assert!(take_halt().is_empty());
    assert!(take_raw().is_empty());
}

#[test]
fn memory_map_gate_halts_on_capacity_dumps_firmware_hex_and_falls_back_to_empty_db() {
    clear_records();

    set_map(vec![MemoryDescriptor::default(); 513]);
    assert!(std::panic::catch_unwind(pre_exit_capture).is_err());
    assert_eq!(take_halt(), b"Memory: ERROR map exceeds the kernel buffer; halting\n".to_vec());
    assert!(take_raw().is_empty());

    set_firmware_map(0x8002_0000_0000_000a);
    let db = pre_exit_capture();
    assert_eq!(db.len(), 0);
    let mut expected = b"Memory: ERROR capturing UEFI memory map: 0x".to_vec();
    expected.extend_from_slice(b"800200000000000a");
    expected.push(b'\n');
    assert_eq!(take_raw(), expected);
    assert!(take_halt().is_empty());

    set_map(vec![MemoryDescriptor::default(); 512]);
    let db = pre_exit_capture();
    assert_eq!(db.len(), 512);
    assert!(take_raw().is_empty());
    assert!(take_halt().is_empty());

    // The firmware fallback is an empty DB: the real pre-exit bitmap call
    // refuses it (no regions), which drives the next gate's halt.
    assert!(mm::pmm::alloc_bitmap(&memory::MemoryDb::empty()).is_none());
}

#[test]
fn bitmap_gate_halts_on_empty_regions_malformed_end_and_pool_failure() {
    clear_records();
    let halt_msg = b"Memory: ERROR frame bitmap allocation failed; halting\n";

    let empty = memory::MemoryDb::empty();
    assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| bitmap_gate(&empty))).is_err());
    assert_eq!(take_halt(), halt_msg.to_vec());
    assert_eq!(take_installed(), None);

    let malformed = db_with(vec![desc(0x10_0000, u64::MAX / 4096, MemoryType::CONVENTIONAL)]);
    assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| bitmap_gate(&malformed))).is_err());
    assert_eq!(take_halt(), halt_msg.to_vec());
    assert_eq!(take_installed(), None);

    let good = db_with(vec![desc(0x10_0000, 0x100, MemoryType::CONVENTIONAL)]);
    POOL_FAIL.set(true);
    assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| bitmap_gate(&good))).is_err());
    assert_eq!(take_halt(), halt_msg.to_vec());
    assert_eq!(take_installed(), None);

    POOL_FAIL.set(false);
    bitmap_gate(&good);
    assert_eq!(take_installed(), Some(8));
    assert!(take_halt().is_empty());
}

// EBS C4's second half, after the handoff: the map `exit_boot_services` handed
// back is adopted once, or the boot halts. The function-level capacity rule
// (512 accepted / 513 refused, no prefix) lives in
// `boot_fragmap_descriptors.rs`; this gate is the decision main.rs makes with
// that answer, on the only code path that runs after firmware is gone.
#[test]
fn final_map_gate_halts_when_the_post_exit_map_exceeds_the_buffer_then_installs_at_capacity() {
    clear_records();
    let halt_msg = b"Memory: ERROR final map exceeds the kernel buffer; halting\n";

    // Over capacity: refuse, never truncate. The gate hands the preformatted
    // bytes to `halt_post_exit` (no formatted logger), and nothing is published
    // for the pool or the page tables to be built from. The fixture stubs
    // `halt_post_exit` as the HALT sink, so RAW stays empty here, as in the
    // capacity halt above; the kernel body's raw-serial write is not extracted.
    let over = MemoryMapOwned {
        descs: vec![MemoryDescriptor::default(); 513],
    };
    assert!(
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| final_map_gate(&over))).is_err()
    );
    assert_eq!(take_halt(), halt_msg.to_vec());
    assert!(take_raw().is_empty());

    // Capacity exactly: the same gate adopts the post-exit map once, whole and
    // in order, through the real one-shot install/installed pair.
    let at_capacity = MemoryMapOwned {
        descs: (0..512)
            .map(|i| desc(0x10_0000 + i as u64 * 0x1000, 1, MemoryType::CONVENTIONAL))
            .collect(),
    };
    final_map_gate(&at_capacity);
    let installed = memory::installed();
    assert_eq!(installed.len(), 512);
    assert_eq!(installed.entries().len(), 512);
    assert_eq!(installed.entries()[0].phys_start, 0x10_0000);
    assert_eq!(
        installed.entries()[511].phys_start,
        0x10_0000 + 511 * 0x1000
    );
}
