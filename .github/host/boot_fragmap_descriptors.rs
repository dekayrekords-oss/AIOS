// BOOT-FRAGMAP v4 host harness: descriptor snapshot capacity.
// Static-only: drives the REAL MemoryDb::capture/from_final_map, CaptureError,
// MAX_DESCRIPTORS and MemoryDb struct extracted verbatim from kernel/src/memory.rs
// by the workflow. Only the UEFI dependency surface (MemoryType, MemoryDescriptor,
// MemoryMapOwned, boot::memory_map, uefi::Status) is stubbed for the host; no
// capacity constant, capacity check, or snapshot logic is copied here.
// No lint-suppression attributes: every stub is exercised by a test.

#[derive(Clone, Copy, Default)]
pub struct MemoryDescriptor;
#[derive(Clone, Copy)]
pub struct MemoryType;
pub struct MemoryMapOwned {
    descs: Vec<MemoryDescriptor>,
}
impl MemoryMapOwned {
    fn entries(&self) -> core::slice::Iter<'_, MemoryDescriptor> {
        self.descs.iter()
    }
}
pub mod uefi {
    pub struct Status;
}
struct MapErr;
impl MapErr {
    fn status(&self) -> uefi::Status {
        uefi::Status
    }
}
thread_local! {
    static MAP: std::cell::RefCell<Option<MemoryMapOwned>> = const { std::cell::RefCell::new(None) };
}
mod boot {
    use super::{MapErr, MemoryMapOwned, MemoryType, MAP};
    pub fn memory_map(_owner: MemoryType) -> Result<MemoryMapOwned, MapErr> {
        MAP.with(|m| m.borrow_mut().take().ok_or(MapErr))
    }
}
fn set_map(descs: Vec<MemoryDescriptor>) {
    MAP.with(|m| *m.borrow_mut() = Some(MemoryMapOwned { descs }));
}
fn descs(n: usize) -> Vec<MemoryDescriptor> {
    vec![MemoryDescriptor; n]
}

// Real MAX_DESCRIPTORS, CaptureError, MemoryDb and impl methods appended here
// by the workflow (file: $RUNNER_TEMP/bf_memory_db.rs).
include!("bf_memory_db.rs");

#[test]
fn descriptor_snapshot_accepts_512_entries() {
    // Firmware-error mapping path: the real capture() turns a failed
    // boot::memory_map into CaptureError::Firmware (constructs that variant).
    let err = MemoryDb::capture(MemoryType)
        .err()
        .expect("no injected map must surface a firmware error");
    assert!(matches!(err, CaptureError::Firmware(_)));

    // Sizing path: real MemoryDb::capture with an injected 512-entry map.
    set_map(descs(512));
    let db = match MemoryDb::capture(MemoryType) {
        Ok(db) => db,
        Err(_) => panic!("512 descriptors must fit sizing capture"),
    };
    assert_eq!(db.len(), 512);
    assert_eq!(db.entries().len(), 512);

    // Final-map path: real MemoryDb::from_final_map with 512 entries.
    let final_map = MemoryMapOwned { descs: descs(512) };
    let db = match MemoryDb::from_final_map(&final_map) {
        Some(db) => db,
        None => panic!("512 descriptors must fit final map"),
    };
    assert_eq!(db.len(), 512);
    assert_eq!(db.entries().len(), 512);
}

#[test]
fn descriptor_snapshot_refuses_513_entries_without_prefix() {
    // Sizing path.
    set_map(descs(513));
    let err = MemoryDb::capture(MemoryType)
        .err()
        .expect("513th descriptor must be refused");
    assert!(matches!(err, CaptureError::ExceedsCapacity));

    // Final-map path: refusal must not keep a prefix.
    let final_map = MemoryMapOwned { descs: descs(513) };
    assert!(
        MemoryDb::from_final_map(&final_map).is_none(),
        "final map over capacity must be refused without a prefix"
    );
}
