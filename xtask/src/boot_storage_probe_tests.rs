//! Real boot allocation helpers, with PCI and heap admissions injected.
#[path = "../../kernel/src/storage/boot_alloc.rs"]
mod boot_alloc;

use boot_alloc::{discover_with, handoff_with, try_box, try_box_with};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};

#[test]
fn discovery_preserves_bus_order_and_resolves_only_after_admission() {
    let trace = RefCell::new(Vec::new());
    let probes = Cell::new(0);
    let devices = discover_with(
        |dev, func| {
            probes.set(probes.get() + 1);
            [(0, 2), (1, 0), (31, 7)].contains(&(dev, func))
        },
        |dev, func| {
            trace.borrow_mut().push(("resolve", dev, func));
            // An unsupported candidate consumes no enumeration index.
            if dev == 1 { None } else { Some((dev, func)) }
        },
        |found, needed| {
            trace.borrow_mut().push(("admit", found.len() as u32, needed as u32));
            found.try_reserve_exact(needed).map_err(|_| ())
        },
    ).unwrap();
    assert_eq!(probes.get(), 32 * 8);
    assert_eq!(devices, [(0, 2), (31, 7)]);
    assert_eq!(*trace.borrow(), [
        ("admit", 0, 1), ("admit", 0, 2), ("admit", 0, 3),
        ("resolve", 0, 2), ("resolve", 1, 0), ("resolve", 31, 7),
    ]);
}

#[test]
fn discovery_refusal_returns_no_partial_or_reindexed_list() {
    for refusal in 0..3 {
        let admissions = Cell::new(0);
        let resolved = RefCell::new(Vec::new());
        let answer = discover_with(
            |dev, func| dev == 0 && func < 3,
            |dev, func| { resolved.borrow_mut().push((dev, func)); Some(func) },
            |found, needed| {
                let ordinal = admissions.get();
                admissions.set(ordinal + 1);
                if ordinal == refusal { return Err(()); }
                found.try_reserve_exact(needed).map_err(|_| ())
            },
        );
        assert_eq!(answer, Err((0, refusal)));
        assert!(resolved.borrow().is_empty());
        assert_eq!(admissions.get(), refusal + 1);
    }
    // A fresh ordinary retry enumerates every original index.
    assert_eq!(discover_with(
        |dev, func| dev == 0 && func < 3,
        |_, func| Some(func),
        |found, needed| found.try_reserve_exact(needed).map_err(|_| ()),
    ).unwrap(), [0, 1, 2]);
}

#[test]
fn discovery_refusal_at_nth_reservation_resolves_no_devices() {
    let candidates = [(0u32, 1u32), (0, 5), (3, 0), (31, 7)];
    for refusal in 0..candidates.len() {
        let admits = RefCell::new(Vec::new());
        let resolved = RefCell::new(Vec::new());
        let answer = discover_with(
            |dev, func| candidates.contains(&(dev, func)),
            |dev, func| { resolved.borrow_mut().push((dev, func)); Some((dev, func)) },
            |found, needed| {
                assert_eq!(found.len(), 0);
                admits.borrow_mut().push(needed);
                if admits.borrow().len() == refusal + 1 { return Err(()); }
                found.try_reserve_exact(needed).map_err(|_| ())
            },
        );
        assert_eq!(answer, Err(candidates[refusal]));
        assert_eq!(*admits.borrow(), (1..=refusal + 1).collect::<Vec<_>>());
        assert!(resolved.borrow().is_empty());
    }
    let resolved = RefCell::new(Vec::new());
    let found = discover_with(
        |dev, func| candidates.contains(&(dev, func)),
        |dev, func| { resolved.borrow_mut().push((dev, func)); Some((dev, func)) },
        |found, needed| found.try_reserve_exact(needed).map_err(|_| ()),
    ).unwrap();
    assert_eq!(*resolved.borrow(), candidates);
    assert_eq!(found, candidates);
}

#[test]
fn discovery_under_reservation_cannot_reach_resolve_or_push() {
    let resolved = Cell::new(false);
    assert_eq!(discover_with(
        |dev, func| dev == 0 && func == 0,
        |_, _| { resolved.set(true); Some(0) },
        |_, _| Ok(()),
    ), Err((0, 0)));
    assert!(!resolved.get());
}

#[test]
fn discovery_without_matches_does_not_allocate_or_resolve() {
    let devices: Vec<()> = discover_with(
        |_, _| false,
        |_, _| panic!("unexpected resolve"),
        |_, _| panic!("unexpected reservation"),
    ).unwrap();
    assert!(devices.is_empty());
}

#[test]
fn handoff_refusal_precedes_scratch_io_and_retry_preserves_roles() {
    for under_reserve in [false, true] {
        let exercised = RefCell::new(Vec::new());
        let calls = Cell::new(0);
        assert_eq!(handoff_with(
            vec![10, 11, 12, 13],
            |index, device| exercised.borrow_mut().push((index, device)),
            |fixtures, additional| {
                calls.set(calls.get() + 1);
                assert!(fixtures.is_empty());
                assert_eq!(additional, 2);
                if under_reserve { Ok(()) } else { Err(()) }
            },
        ), Err(()));
        assert_eq!(calls.get(), 1);
        assert!(exercised.borrow().is_empty());

        let fixtures = handoff_with(
            vec![10, 11, 12, 13],
            |index, device| exercised.borrow_mut().push((index, device)),
            |fixtures, additional| fixtures.try_reserve_exact(additional).map_err(|_| ()),
        ).unwrap();
        assert_eq!(*exercised.borrow(), [(0, 10), (1, 11)]);
        assert_eq!(fixtures, [(2, 12), (3, 13)]);
    }
}

#[test]
fn scratch_only_handoff_needs_no_fixture_reservation() {
    for count in 0..=2 {
        let exercised = RefCell::new(Vec::new());
        let fixtures = handoff_with(
            (0..count).collect(),
            |index, device| exercised.borrow_mut().push((index, device)),
            |_, _| panic!("scratch-only list must not reserve"),
        ).unwrap();
        assert!(fixtures.is_empty());
        assert_eq!(*exercised.borrow(), (0..count).enumerate().collect::<Vec<_>>());
    }
}

#[derive(Debug)]
struct Owned(Rc<Cell<usize>>);
impl Drop for Owned {
    fn drop(&mut self) { self.0.set(self.0.get() + 1); }
}

#[test]
fn box_refusal_returns_ownership_then_retry_drops_exactly_once() {
    let drops = Rc::new(Cell::new(0));
    let value = try_box_with(Owned(drops.clone()), || Err(())).unwrap_err();
    assert_eq!(drops.get(), 0);
    let boxed = try_box(value).unwrap();
    assert_eq!(drops.get(), 0);
    drop(boxed);
    assert_eq!(drops.get(), 1);
}

#[test]
fn boxed_values_keep_alignment_and_trait_object_ownership() {
    #[repr(align(128))]
    struct Aligned(Owned, u8);
    trait Value { fn byte(&self) -> u8; }
    impl Value for Aligned {
        fn byte(&self) -> u8 {
            assert_eq!(self.0.0.get(), 0);
            self.1
        }
    }
    let drops = Rc::new(Cell::new(0));
    let boxed = try_box(Aligned(Owned(drops.clone()), 42)).ok().unwrap();
    assert_eq!((&*boxed as *const Aligned as usize) % 128, 0);
    let erased: Box<dyn Value> = boxed;
    assert_eq!(erased.byte(), 42);
    drop(erased);
    assert_eq!(drops.get(), 1);
}

#[test]
fn zero_sized_box_keeps_alignment_and_runs_its_destructor() {
    static DROPS: AtomicUsize = AtomicUsize::new(0);
    #[derive(Debug)]
    #[repr(align(128))]
    struct Zero;
    impl Drop for Zero {
        fn drop(&mut self) { DROPS.fetch_add(1, Ordering::SeqCst); }
    }
    assert_eq!(std::mem::size_of::<Zero>(), 0);
    let boxed = try_box(Zero).unwrap();
    assert_eq!((&*boxed as *const Zero as usize) % 128, 0);
    assert_eq!(DROPS.load(Ordering::SeqCst), 0);
    drop(boxed);
    assert_eq!(DROPS.load(Ordering::SeqCst), 1);
}

#[test]
fn constructor_refusal_happens_before_open_and_success_retains_value() {
    use boot_alloc::{try_box_construct_with, ConstructError};
    let opened = Cell::new(false);
    let result = try_box_construct_with(|| Err(()), || -> Result<u32, ()> {
        opened.set(true);
        Ok(42)
    });
    assert_eq!(result, Err(ConstructError::AllocationRefused));
    assert!(!opened.get());
    let result = try_box_construct_with(|| Ok(()), || -> Result<u32, ()> {
        opened.set(true);
        Ok(42)
    }).unwrap();
    assert_eq!(*result, 42);
    assert!(opened.get());
    assert_eq!(*boot_alloc::try_box_construct(|| -> Result<u32, ()> { Ok(7) }).unwrap(), 7);
}

#[test]
fn slurp_reservation_refusal_closes_the_real_open_handle() {
    use aios_vfs::{DirEntry, FileSystem, Handle, MemFs, OpenFlags, Path, SeekFrom, Stat, VfsError};
    struct Tracking { inner: MemFs, closes: usize }
    impl FileSystem for Tracking {
        fn stat(&mut self, p: &Path) -> Result<Stat, VfsError> { self.inner.stat(p) }
        fn open(&mut self, p: &Path, f: OpenFlags) -> Result<Handle, VfsError> { self.inner.open(p, f) }
        fn read(&mut self, h: Handle, b: &mut [u8]) -> Result<usize, VfsError> { self.inner.read(h, b) }
        fn write(&mut self, h: Handle, b: &[u8]) -> Result<usize, VfsError> { self.inner.write(h, b) }
        fn seek(&mut self, h: Handle, p: SeekFrom) -> Result<u64, VfsError> { self.inner.seek(h, p) }
        fn close(&mut self, h: Handle) -> Result<(), VfsError> { self.closes += 1; self.inner.close(h) }
        fn create_dir(&mut self, p: &Path) -> Result<(), VfsError> { self.inner.create_dir(p) }
        fn read_dir(&mut self, p: &Path) -> Result<Vec<DirEntry>, VfsError> { self.inner.read_dir(p) }
        fn remove(&mut self, p: &Path) -> Result<(), VfsError> { self.inner.remove(p) }
    }
    let path = Path::parse("/fixture").unwrap();
    let mut fs = Tracking { inner: MemFs::new(), closes: 0 };
    let h = fs.open(&path, OpenFlags::CREATE).unwrap();
    fs.write(h, b"fixture bytes").unwrap();
    fs.close(h).unwrap();
    assert_eq!(boot_alloc::slurp_with_reserve(&mut fs, &path, 100, |_, _| Err(())), Err(VfsError::AllocationRefused));
    assert_eq!(fs.closes, 2);
    assert_eq!(boot_alloc::slurp_with_reserve(&mut fs, &path, 100, |v, n| v.try_reserve(n).map_err(|_| ())).unwrap(), b"fixture bytes");
    assert_eq!(fs.closes, 3);

    // An admission hook reporting success must still supply actual capacity.
    let reservations = Cell::new(0);
    assert_eq!(
        boot_alloc::slurp_with_reserve(&mut fs, &path, 100, |out, n| {
            reservations.set(reservations.get() + 1);
            assert_eq!(out.capacity(), 0);
            assert!(n > 0);
            Ok(())
        }),
        Err(VfsError::AllocationRefused)
    );
    assert_eq!(reservations.get(), 1);
    assert_eq!(fs.closes, 4);
    assert_eq!(boot_alloc::slurp_with_reserve(&mut fs, &path, 100, |v, n| v.try_reserve(n).map_err(|_| ())).unwrap(), b"fixture bytes");
    assert_eq!(fs.closes, 5);
}

#[test]
fn discovery_snapshot_never_rescans_candidates_after_resolution_changes_bus() {
    let candidates = [(0u32, 0u32), (1, 0), (31, 7)];
    let changed = Cell::new(false);
    let probes = Cell::new(0);
    let resolved = RefCell::new(Vec::new());
    let admissions = RefCell::new(Vec::new());
    let capacity = Cell::new(0);
    let pointer = Cell::new(0usize);
    let found = discover_with(
        |dev, func| {
            probes.set(probes.get() + 1);
            // A second matching pass would now discover every bus position.
            // Admission must resolve only the original fixed snapshot.
            changed.get() || candidates.contains(&(dev, func))
        },
        |dev, func| {
            assert_eq!(probes.get(), 32 * 8);
            assert_eq!(*admissions.borrow(), [1, 2, 3]);
            resolved.borrow_mut().push((dev, func));
            changed.set(true);
            // One admitted function can disappear. Its slot is retained;
            // no newly appearing function can take its enumeration role.
            if dev == 1 { None } else { Some((dev, func)) }
        },
        |found, needed| {
            assert!(resolved.borrow().is_empty());
            assert_eq!(found.len(), 0);
            admissions.borrow_mut().push(needed);
            found.try_reserve_exact(needed).map_err(|_| ())?;
            capacity.set(found.capacity());
            pointer.set(found.as_ptr() as usize);
            Ok(())
        },
    ).unwrap();
    assert!(changed.get());
    assert_eq!(probes.get(), 32 * 8);
    assert_eq!(*resolved.borrow(), candidates);
    assert_eq!(*admissions.borrow(), [1, 2, 3]);
    assert_eq!(found, [(0, 0), (31, 7)]);
    assert_eq!(found.capacity(), capacity.get());
    assert_eq!(found.as_ptr() as usize, pointer.get());
}
