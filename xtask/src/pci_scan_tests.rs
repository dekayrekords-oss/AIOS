use super::pci_scan;

#[derive(Clone, Copy, Debug)]
struct PciScanFakeFn {
    bus: u8,
    dev: u8,
    func: u8,
    multifunction: bool,
    secondary_bus: Option<u8>,
}

struct PciScanFakeAccess<'a> {
    table: &'a [PciScanFakeFn],
    log: std::vec::Vec<(u8, u8, u8)>,
    reads: std::vec::Vec<(u8, u8, u8)>,
}

impl PciScanFakeAccess<'_> {
    fn new(table: &[PciScanFakeFn]) -> PciScanFakeAccess<'_> {
        PciScanFakeAccess {
            table,
            log: std::vec::Vec::new(),
            reads: std::vec::Vec::new(),
        }
    }
}

impl pci_scan::BusAccess for PciScanFakeAccess<'_> {
    fn read(&mut self, bus: u8, dev: u8, func: u8) -> Option<pci_scan::FnInfo> {
        self.reads.push((bus, dev, func));
        self.table
            .iter()
            .find(|f| f.bus == bus && f.dev == dev && f.func == func)
            .map(|f| pci_scan::FnInfo {
                multifunction: f.multifunction,
                secondary_bus: f.secondary_bus,
            })
    }

    fn visit(&mut self, bus: u8, dev: u8, func: u8, _info: pci_scan::FnInfo) {
        self.log.push((bus, dev, func));
    }
}

fn pci_scan_fake(
    bus: u8,
    dev: u8,
    func: u8,
    multifunction: bool,
    secondary_bus: Option<u8>,
) -> PciScanFakeFn {
    PciScanFakeFn {
        bus,
        dev,
        func,
        multifunction,
        secondary_bus,
    }
}

#[test]
fn pci_scan_multifunction_enumerates_functions_1_to_7() {
    let table = [
        pci_scan_fake(0, 1, 0, true, None),
        pci_scan_fake(0, 1, 1, false, None),
        pci_scan_fake(0, 1, 2, false, None),
        pci_scan_fake(0, 1, 7, false, None),
    ];
    let mut access = PciScanFakeAccess::new(&table);
    pci_scan::scan_hierarchy(&mut access);
    assert_eq!(
        access.log,
        vec![(0, 1, 0), (0, 1, 1), (0, 1, 2), (0, 1, 7)]
    );
    assert!(access.reads.contains(&(0, 1, 1)));
    assert!(access.reads.contains(&(0, 1, 7)));
}

#[test]
fn pci_scan_single_function_does_not_probe_functions_1_to_7() {
    let table = [
        pci_scan_fake(0, 2, 0, false, None),
        pci_scan_fake(0, 2, 1, false, None),
    ];
    let mut access = PciScanFakeAccess::new(&table);
    pci_scan::scan_hierarchy(&mut access);
    assert_eq!(access.log, vec![(0, 2, 0)]);
    assert!(!access.reads.contains(&(0, 2, 1)));
}

#[test]
fn pci_scan_descends_bridge_on_nonzero_function() {
    let table = [
        pci_scan_fake(0, 3, 0, true, None),
        pci_scan_fake(0, 3, 1, false, Some(1)),
        pci_scan_fake(1, 0, 0, false, None),
    ];
    let mut access = PciScanFakeAccess::new(&table);
    pci_scan::scan_hierarchy(&mut access);
    assert_eq!(access.log, vec![(0, 3, 0), (0, 3, 1), (1, 0, 0)]);
}

#[test]
fn pci_scan_self_ancestor_cyclic_and_zero_secondary_do_not_rescan() {
    let table = [
        pci_scan_fake(0, 4, 0, true, Some(0)), // self/zero ancestor
        pci_scan_fake(0, 4, 1, false, Some(1)),
        pci_scan_fake(1, 0, 0, true, Some(0)), // ancestor
        pci_scan_fake(1, 0, 1, false, Some(2)),
        pci_scan_fake(2, 0, 0, true, Some(1)), // cycle
        pci_scan_fake(2, 0, 1, false, Some(2)), // self
    ];
    let mut access = PciScanFakeAccess::new(&table);
    pci_scan::scan_hierarchy(&mut access);
    assert_eq!(
        access.log,
        vec![(0, 4, 0), (0, 4, 1), (1, 0, 0), (1, 0, 1), (2, 0, 0), (2, 0, 1)]
    );
    let bus0_func0_reads = access.reads.iter().filter(|&&r| r == (0, 0, 0)).count();
    assert_eq!(bus0_func0_reads, 1);
}

#[test]
fn pci_scan_depth_limit_stops_descent() {
    // Chain: bus 0 -> 1 -> ... -> 13 (depth 13 from bus 0)
    let mut table = std::vec::Vec::new();
    for bus in 0u8..=13u8 {
        let secondary = if bus < 13 { Some(bus + 1) } else { None };
        table.push(pci_scan_fake(bus, 0, 0, false, secondary));
    }
    let mut access = PciScanFakeAccess::new(&table.as_slice());
    pci_scan::scan_hierarchy(&mut access);
    // depth 0 visits bus 0, ..., depth 12 visits bus 12, depth 13 would visit bus 13 but is over limit.
    let visited_buses: std::vec::Vec<u8> = access.log.iter().map(|v| v.0).collect();
    assert!(visited_buses.contains(&12));
    assert!(!visited_buses.contains(&13));
    assert_eq!(visited_buses.last().copied(), Some(12));
}

#[test]
fn pci_scan_visit_order_is_deterministic() {
    let table = [
        pci_scan_fake(0, 0, 0, false, Some(1)),
        pci_scan_fake(0, 5, 0, true, None),
        pci_scan_fake(0, 5, 2, false, None),
        pci_scan_fake(1, 1, 0, false, None),
    ];
    let mut access = PciScanFakeAccess::new(&table);
    pci_scan::scan_hierarchy(&mut access);
    // scan_bus visits/dev probes in bus/dev/func order, but descends a discovered
    // secondary bus immediately after the device that reported it (B52 order).
    assert_eq!(
        access.log,
        vec![(0, 0, 0), (1, 1, 0), (0, 5, 0), (0, 5, 2)]
    );
}
