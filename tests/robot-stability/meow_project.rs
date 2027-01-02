use aios_storage_block::{BlockDevice, BlockError, BlockInfo, SyncError};
use desktop_apps::notes_client::Home;
use std::sync::{
    atomic::{AtomicUsize, Ordering::SeqCst},
    Arc,
};
use vault::Vault;
use work_path::Firmware;
use work_project::{Bus, Pending, Refusal, Ticket, SLOT};
use work_runtime::{Project, Session};
use work_store::{fixture, Fault, Owner, SECTORS};

const ID: &str = "project-v1-0123456789abcdef0123456789abcdef";
const OTHER_ID: &str = "project-v1-0123456789abcdef0123456789abcde0";
const LABEL: [u8; 16] = [1, 35, 69, 103, 137, 171, 205, 239, 1, 35, 69, 103, 137, 171, 205, 239];
const ASSIST: &str = "local-v1";
const BLOCK: u32 = 0x1042_1af4;
const LEGACY: u32 = 0x1001_1af4;

#[derive(Clone)]
struct Fw {
    sig: [u8; 4],
    dir: Vec<u8>,
    items: Vec<(u16, Vec<u8>)>,
    key: u16,
    pos: usize,
    saw_dir: bool,
}

fn entry_raw(size: u32, key: u16, reserved: [u8; 2], name: &[u8]) -> Vec<u8> {
    let mut s = size.to_be_bytes().to_vec();
    s.extend(key.to_be_bytes());
    s.extend(reserved);
    s.extend(name);
    s.resize(64, 0);
    s
}

fn entry(size: u32, key: u16, name: &str) -> Vec<u8> {
    entry_raw(size, key, [0, 0], name.as_bytes())
}

impl Fw {
    fn from_items(specs: &[(&str, u16, &[u8])]) -> Self {
        let mut dir = (specs.len() as u32).to_be_bytes().to_vec();
        let mut items = Vec::new();
        for &(name, key, data) in specs {
            dir.extend(entry(data.len() as u32, key, name));
            items.push((key, data.to_vec()));
        }
        Self {
            sig: *b"QEMU",
            dir,
            items,
            key: 0,
            pos: 0,
            saw_dir: false,
        }
    }

    fn non_qemu(sig: [u8; 4]) -> Self {
        Self {
            sig,
            dir: Vec::new(),
            items: Vec::new(),
            key: 0,
            pos: 0,
            saw_dir: false,
        }
    }

    fn memory_default() -> Self {
        Self::from_items(&[("etc/boot-fail-wait", 0x21, b"23bytes-of-boot-wait---")])
    }

    fn project(id: &str) -> Self {
        Self::from_items(&[
            ("etc/boot-fail-wait", 0x21, b"wait"),
            ("opt/meow.workspace", 0x22, id.as_bytes()),
        ])
    }

    fn assistant(val: &str) -> Self {
        Self::from_items(&[
            ("etc/boot-fail-wait", 0x21, b"wait"),
            ("opt/aios.assistant", 0x23, val.as_bytes()),
        ])
    }

    fn both(id: &str, val: &str) -> Self {
        Self::from_items(&[
            ("etc/boot-fail-wait", 0x21, b"wait"),
            ("opt/meow.workspace", 0x22, id.as_bytes()),
            ("opt/aios.assistant", 0x23, val.as_bytes()),
        ])
    }

    fn item_mut(&mut self, key: u16) -> &mut Vec<u8> {
        self.items
            .iter_mut()
            .find(|(k, _)| *k == key)
            .map(|(_, v)| v)
            .expect("item key present")
    }
}

impl Firmware for Fw {
    fn select(&mut self, key: u16) {
        if key == 0x19 {
            self.saw_dir = true;
        }
        self.key = key;
        self.pos = 0;
    }

    fn byte(&mut self) -> u8 {
        let bytes: &[u8] = match self.key {
            0 => &self.sig,
            0x19 => &self.dir,
            k => self
                .items
                .iter()
                .find(|(ik, _)| *ik == k)
                .map(|(_, v)| v.as_slice())
                .unwrap_or(&[]),
        };
        let out = bytes.get(self.pos).copied().unwrap_or(0);
        self.pos += 1;
        out
    }
}

fn admit(fw: &mut Fw, desktop: bool) -> Result<Option<Ticket>, Refusal> {
    let pending = Pending::inspect(fw)?;
    pending.confirm(fw, desktop)
}

fn project_ticket() -> Ticket {
    admit(&mut Fw::project(ID), true).unwrap().unwrap()
}

#[derive(Default)]
struct Counts {
    reads: AtomicUsize,
    writes: AtomicUsize,
    flushes: AtomicUsize,
    dropped: AtomicUsize,
}

struct Mock {
    counts: Arc<Counts>,
    data: Vec<u8>,
    readonly: bool,
    flip_readonly_on_read: Option<usize>,
    fail_read_at: Option<usize>,
    count: u64,
    size: u32,
}

impl Drop for Mock {
    fn drop(&mut self) {
        self.counts.dropped.fetch_add(1, SeqCst);
    }
}

impl BlockDevice for Mock {
    fn info(&self) -> BlockInfo {
        BlockInfo {
            sector_count: self.count,
            sector_size: self.size,
        }
    }

    fn read_only(&self) -> bool {
        self.readonly
    }

    fn read_sector(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), BlockError> {
        let n = self.counts.reads.fetch_add(1, SeqCst) + 1;
        if self.flip_readonly_on_read == Some(n) {
            self.readonly = true;
        }
        if self.fail_read_at == Some(n) {
            return Err(BlockError::ReadError);
        }
        let i = lba as usize * 512;
        buf.copy_from_slice(&self.data[i..i + 512]);
        Ok(())
    }

    fn write_sector(&mut self, lba: u64, buf: &[u8]) -> Result<(), BlockError> {
        assert!((1..SECTORS - 1).contains(&lba));
        self.counts.writes.fetch_add(1, SeqCst);
        let i = lba as usize * 512;
        self.data[i..i + 512].copy_from_slice(buf);
        Ok(())
    }

    fn flush(&mut self) -> Result<(), SyncError> {
        self.counts.flushes.fetch_add(1, SeqCst);
        Ok(())
    }
}

struct Port {
    ids: [u32; 256],
    calls: usize,
    opens: usize,
    flip: usize,
    flush_ok: bool,
    unit: Option<Mock>,
    counts: Arc<Counts>,
}

impl Port {
    fn empty() -> Self {
        let mut ids = [u32::MAX; 256];
        ids[(SLOT * 8) as usize] = BLOCK;
        Self {
            ids,
            calls: 0,
            opens: 0,
            flip: usize::MAX,
            flush_ok: true,
            unit: None,
            counts: Arc::new(Counts::default()),
        }
    }

    fn with_fixture(label: [u8; 16], user: u64) -> Self {
        let mut p = Self::empty();
        let v = Vault::seed(user, &[("hello.txt", b"Known data")]).unwrap();
        let data = fixture(Owner::new(label, user).unwrap(), &v.image()).unwrap();
        p.unit = Some(Mock {
            counts: p.counts.clone(),
            data,
            readonly: false,
            flip_readonly_on_read: None,
            fail_read_at: None,
            count: SECTORS,
            size: 512,
        });
        p
    }

    fn new() -> Self {
        Self::with_fixture(LABEL, Session::workspace_user())
    }

    fn no_publish(&self) {
        assert_eq!(self.counts.writes.load(SeqCst), 0);
        assert_eq!(self.counts.flushes.load(SeqCst), 0);
        assert_eq!(self.counts.dropped.load(SeqCst), 0);
    }

    fn refuse(&mut self, expected: Refusal) {
        let out: Result<Option<Project>, Refusal> = project_ticket().open(self);
        assert_eq!(out.err(), Some(expected));
        self.no_publish();
    }
}

impl Bus for Port {
    type Unit = Mock;

    fn identity(&mut self, device: u32, function: u32) -> u32 {
        let pos = (device * 8 + function) as usize;
        assert_eq!(self.calls % 256, pos);
        self.calls += 1;
        if self.calls == self.flip {
            return if pos == (SLOT * 8) as usize { 0 } else { LEGACY };
        }
        self.ids[pos]
    }

    fn attach_slot(&mut self) -> Option<(Mock, bool)> {
        assert_eq!(self.calls, 512);
        self.opens += 1;
        Some((self.unit.take()?, self.flush_ok))
    }
}

#[test]
fn non_qemu_and_no_opt_default_to_memory() {
    for sig in [[0xff; 4], *b"QEMX", [0; 4]] {
        let mut fw = Fw::non_qemu(sig);
        let ticket = admit(&mut fw, true).unwrap().unwrap();
        assert!(!fw.saw_dir);
        assert!(!ticket.mounted());
        assert!(!ticket.assistant());

        let mut port = Port::new();
        assert!(ticket.open(&mut port).unwrap().is_none());
        assert_eq!((port.calls, port.opens), (0, 0));

        assert!(admit(&mut Fw::non_qemu(sig), false).unwrap().is_none());
    }

    let mut empty = Fw::from_items(&[]);
    let ticket = admit(&mut empty, true).unwrap().unwrap();
    assert!(!ticket.mounted() && !ticket.assistant());
    let mut port = Port::new();
    assert!(ticket.open(&mut port).unwrap().is_none());
    assert_eq!((port.calls, port.opens), (0, 0));

    let mut normal = Fw::memory_default();
    let ticket = admit(&mut normal, true).unwrap().unwrap();
    assert!(!ticket.mounted() && !ticket.assistant());
    assert!(ticket.open(&mut port).unwrap().is_none());
    assert_eq!((port.calls, port.opens), (0, 0));
}

#[test]
fn independent_workspace_and_assistant_without_boot_selector() {
    let mut proj_fw = Fw::project(ID);
    let t_proj = admit(&mut proj_fw, true).unwrap().unwrap();
    assert!(t_proj.mounted());
    assert!(!t_proj.assistant());

    let mut asst_fw = Fw::assistant(ASSIST);
    let t_asst = admit(&mut asst_fw, true).unwrap().unwrap();
    assert!(!t_asst.mounted());
    assert!(t_asst.assistant());
    let mut port = Port::new();
    assert!(t_asst.open(&mut port).unwrap().is_none());
    assert_eq!((port.calls, port.opens), (0, 0));

    let mut both_fw = Fw::both(ID, ASSIST);
    let t_both = admit(&mut both_fw, true).unwrap().unwrap();
    assert!(t_both.mounted());
    assert!(t_both.assistant());

    let mut rev_fw = Fw::from_items(&[
        ("opt/aios.assistant", 0x30, ASSIST.as_bytes()),
        ("opt/aios.boot", 0x31, b"desktop"),
        ("opt/meow.workspace", 0x32, ID.as_bytes()),
    ]);
    let t_rev = admit(&mut rev_fw, true).unwrap().unwrap();
    assert!(t_rev.mounted());
    assert!(t_rev.assistant());
}

#[test]
fn legacy_selftest_and_legacy_selectors_preserved_when_no_new_services() {
    let mut selftest = Fw::from_items(&[("opt/aios.boot", 0x22, b"selftest")]);
    assert!(admit(&mut selftest, false).unwrap().is_none());
    assert_eq!(admit(&mut selftest, true).err(), Some(Refusal::Mode));

    let mut desktop = Fw::from_items(&[("opt/aios.boot", 0x22, b"desktop")]);
    let ticket = admit(&mut desktop, true).unwrap().unwrap();
    assert!(!ticket.mounted() && !ticket.assistant());
    assert_eq!(admit(&mut desktop, false).err(), Some(Refusal::Mode));

    for val in [&b"DESKTOP\n"[..], &b" desktop "[..], &b"Desktop\0"[..]] {
        let mut fw = Fw::from_items(&[("opt/aios.boot", 0x22, val)]);
        let t = admit(&mut fw, true).unwrap().unwrap();
        assert!(!t.mounted() && !t.assistant());
        assert_eq!(admit(&mut fw, false).err(), Some(Refusal::Mode));
    }

    for val in [&b"SELFTEST\n"[..], &b"bogus"[..], &b""[..]] {
        let mut fw = Fw::from_items(&[("opt/aios.boot", 0x22, val)]);
        assert!(admit(&mut fw, false).unwrap().is_none());
        assert_eq!(admit(&mut fw, true).err(), Some(Refusal::Mode));
    }

    // Oversized legacy opt/aios.boot (no new services) stays on selftest path.
    let mut oversized = Fw::from_items(&[("opt/aios.boot", 0x22, &[b'x'; 100])]);
    assert!(admit(&mut oversized, false).unwrap().is_none());
    assert_eq!(admit(&mut oversized, true).err(), Some(Refusal::Mode));

    // Legacy non-service opt/ key keeps working when no new services are requested.
    let mut legacy_opt = Fw::from_items(&[
        ("opt/ovmf/X-PciMmio64Mb", 0x22, b"65536"),
        ("opt/aios.boot", 0x23, b"selftest"),
    ]);
    assert!(admit(&mut legacy_opt, false).unwrap().is_none());

    let mut legacy_desk = Fw::from_items(&[("opt/ovmf/X-PciMmio64Mb", 0x22, b"65536")]);
    let t = admit(&mut legacy_desk, true).unwrap().unwrap();
    assert!(!t.mounted() && !t.assistant());
}

#[test]
fn desktop_only_service_admission_refuses_selftest_and_non_exact_boot() {
    for mut fw in [Fw::project(ID), Fw::assistant(ASSIST), Fw::both(ID, ASSIST)] {
        assert_eq!(admit(&mut fw, false).err(), Some(Refusal::Mode));
    }

    for specs in [
        vec![
            ("opt/aios.boot", 0x21, &b"selftest"[..]),
            ("opt/meow.workspace", 0x22, ID.as_bytes()),
        ],
        vec![
            ("opt/aios.boot", 0x21, &b"selftest"[..]),
            ("opt/aios.assistant", 0x22, ASSIST.as_bytes()),
        ],
        vec![
            ("opt/aios.boot", 0x21, &b"selftest"[..]),
            ("opt/meow.workspace", 0x22, ID.as_bytes()),
            ("opt/aios.assistant", 0x23, ASSIST.as_bytes()),
        ],
    ] {
        let mut fw = Fw::from_items(&specs);
        assert_eq!(admit(&mut fw, false).err(), Some(Refusal::Mode));
        assert_eq!(admit(&mut fw, true).err(), Some(Refusal::Mode));
    }

    for bad_boot in [
        &b"Desktop"[..],
        &b"desktop\n"[..],
        &b"desktop\0"[..],
        &b"selftest\n"[..],
        &b"bogus"[..],
        &b""[..],
        &[b'a'; 65][..],
    ] {
        let mut fw_p = Fw::from_items(&[
            ("opt/aios.boot", 0x21, bad_boot),
            ("opt/meow.workspace", 0x22, ID.as_bytes()),
        ]);
        assert_eq!(Pending::inspect(&mut fw_p).err(), Some(Refusal::Firmware));

        let mut fw_a = Fw::from_items(&[
            ("opt/aios.boot", 0x21, bad_boot),
            ("opt/aios.assistant", 0x22, ASSIST.as_bytes()),
        ]);
        assert_eq!(Pending::inspect(&mut fw_a).err(), Some(Refusal::Firmware));
    }
}

#[test]
fn workspace_value_exact_lowercase_nonzero_hex_or_refuse() {
    for bad in [
        "workspace-v1",
        "project-v1-00000000000000000000000000000000",
        "PROJECT-v1-0123456789abcdef0123456789abcdef",
        "project-v1-0123456789ABCDEF0123456789abcdef",
        "project-v2-0123456789abcdef0123456789abcdef",
        "project-v1-0123456789abcdef0123456789abcde",
        "project-v1-0123456789abcdef0123456789abcdef\n",
        "project-v1-0123456789abcdef0123456789abcdef\0",
        "project-v1-",
        "",
    ] {
        assert_eq!(
            Pending::inspect(&mut Fw::project(bad)).err(),
            Some(Refusal::Firmware)
        );
    }

    // Truncated stream with directory claiming 43 bytes.
    let mut trunc = Fw::project(ID);
    trunc.item_mut(0x22).pop();
    assert_eq!(Pending::inspect(&mut trunc).err(), Some(Refusal::Firmware));

    let mut cases = 0usize;
    let mut accepted = 0usize;
    for i in 0..ID.len() {
        for byte in 0..=255u8 {
            let mut fw = Fw::project(ID);
            fw.item_mut(0x22)[i] = byte;
            let res = Pending::inspect(&mut fw);
            let legal = if i < 11 {
                ID.as_bytes()[i] == byte
            } else {
                b"0123456789abcdef".contains(&byte)
            };
            assert_eq!(res.is_ok(), legal);
            accepted += usize::from(res.is_ok());
            cases += 1;
        }
    }
    assert_eq!((cases, accepted), (11008, 523));
}

#[test]
fn assistant_value_exact_local_v1_or_refuse() {
    for bad in [
        "LOCAL-V1",
        "local-v2",
        "local-v1\n",
        "local-v1\0",
        "local-v",
        " local-v1",
        "",
    ] {
        assert_eq!(
            Pending::inspect(&mut Fw::assistant(bad)).err(),
            Some(Refusal::Firmware)
        );
    }

    // Truncated stream with directory claiming 8 bytes.
    let mut trunc = Fw::assistant(ASSIST);
    trunc.item_mut(0x23).pop();
    assert_eq!(Pending::inspect(&mut trunc).err(), Some(Refusal::Firmware));

    let mut cases = 0usize;
    let mut accepted = 0usize;
    for i in 0..ASSIST.len() {
        for byte in 0..=255u8 {
            let mut fw = Fw::assistant(ASSIST);
            fw.item_mut(0x23)[i] = byte;
            let res = Pending::inspect(&mut fw);
            let legal = ASSIST.as_bytes()[i] == byte;
            assert_eq!(res.is_ok(), legal);
            accepted += usize::from(res.is_ok());
            cases += 1;
        }
    }
    assert_eq!((cases, accepted), (2048, 8));
}

#[test]
fn directory_faults_malformed_duplicate_oversize_alias_and_unexpected_opt() {
    // Count overflow and truncated directory.
    let mut big = Fw::memory_default();
    big.dir[..4].copy_from_slice(&257u32.to_be_bytes());
    assert_eq!(Pending::inspect(&mut big).err(), Some(Refusal::Firmware));

    let mut max = Fw::memory_default();
    max.dir[..4].copy_from_slice(&u32::MAX.to_be_bytes());
    assert_eq!(Pending::inspect(&mut max).err(), Some(Refusal::Firmware));

    let mut short_dir = Fw::project(ID);
    short_dir.dir[..4].copy_from_slice(&3u32.to_be_bytes());
    assert_eq!(Pending::inspect(&mut short_dir).err(), Some(Refusal::Firmware));

    // Invalid and alias selectors.
    for bad_key in [0x0000u16, 0x0019, 0x001f, 0x4000, 0x4022, 0x8022, 0xffff] {
        let mut fw = Fw::from_items(&[("opt/meow.workspace", bad_key, ID.as_bytes())]);
        assert_eq!(Pending::inspect(&mut fw).err(), Some(Refusal::Firmware));
    }
    let mut dup_key = Fw::from_items(&[
        ("etc/boot-fail-wait", 0x22, b"wait"),
        ("opt/meow.workspace", 0x22, ID.as_bytes()),
    ]);
    assert_eq!(Pending::inspect(&mut dup_key).err(), Some(Refusal::Firmware));

    // Non-zero reserved bytes.
    for reserved in [[0, 1], [1, 0]] {
        let mut fw = Fw::project(ID);
        fw.dir[4 + 64 + 6..4 + 64 + 8].copy_from_slice(&reserved);
        assert_eq!(Pending::inspect(&mut fw).err(), Some(Refusal::Firmware));
    }

    // Oversize (56 non-NUL bytes), empty, non-graphic, non-zero tail after NUL.
    for bad_name in [
        vec![b'a'; 56],
        vec![],
        b"opt/meow workspace".to_vec(),
        b"opt/meow\tworkspace".to_vec(),
        b"opt/meow\nworkspace".to_vec(),
        b"opt/meow\x7fworkspace".to_vec(),
        b"opt/meow\x80workspace".to_vec(),
    ] {
        let mut dir = 1u32.to_be_bytes().to_vec();
        dir.extend(entry_raw(4, 0x21, [0, 0], &bad_name));
        let mut fw = Fw {
            sig: *b"QEMU",
            dir,
            items: vec![(0x21, b"abcd".to_vec())],
            key: 0,
            pos: 0,
            saw_dir: false,
        };
        assert_eq!(Pending::inspect(&mut fw).err(), Some(Refusal::Firmware));
    }

    let mut bad_tail = Fw::project(ID);
    bad_tail.dir[4 + 64 + 63] = 1;
    assert_eq!(Pending::inspect(&mut bad_tail).err(), Some(Refusal::Firmware));

    // Duplicate names (both service keys and regular entries, with valid payloads).
    for (name, payload) in [
        ("opt/meow.workspace", ID.as_bytes()),
        ("opt/aios.assistant", ASSIST.as_bytes()),
        ("opt/aios.boot", &b"desktop"[..]),
        ("etc/boot-fail-wait", &b"wait"[..]),
    ] {
        let mut fw = Fw::from_items(&[(name, 0x21, payload), (name, 0x22, payload)]);
        assert_eq!(Pending::inspect(&mut fw).err(), Some(Refusal::Firmware));
    }

    // Case-spoofed service or boot keys.
    for spoof in [
        "OPT/meow.workspace",
        "opt/MEOW.WORKSPACE",
        "OPT/aios.assistant",
        "opt/AIOS.ASSISTANT",
        "OPT/aios.boot",
    ] {
        let mut fw = Fw::from_items(&[(spoof, 0x21, b"anything")]);
        assert_eq!(Pending::inspect(&mut fw).err(), Some(Refusal::Firmware));
    }

    // Unexpected opt/ keys before or after a requested service.
    for extra in ["opt/unrelated", "opt/legacy", "opt/"] {
        let mut before_p = Fw::from_items(&[
            (extra, 0x21, b"x"),
            ("opt/meow.workspace", 0x22, ID.as_bytes()),
        ]);
        assert_eq!(Pending::inspect(&mut before_p).err(), Some(Refusal::Firmware));

        let mut after_p = Fw::from_items(&[
            ("opt/meow.workspace", 0x22, ID.as_bytes()),
            (extra, 0x21, b"x"),
        ]);
        assert_eq!(Pending::inspect(&mut after_p).err(), Some(Refusal::Firmware));

        let mut before_a = Fw::from_items(&[
            (extra, 0x21, b"x"),
            ("opt/aios.assistant", 0x23, ASSIST.as_bytes()),
        ]);
        assert_eq!(Pending::inspect(&mut before_a).err(), Some(Refusal::Firmware));

        let mut after_a = Fw::from_items(&[
            ("opt/aios.assistant", 0x23, ASSIST.as_bytes()),
            (extra, 0x21, b"x"),
        ]);
        assert_eq!(Pending::inspect(&mut after_a).err(), Some(Refusal::Firmware));
    }

    // Size mismatch in directory entry.
    for size in [42u32, 44u32] {
        let mut fw = Fw::project(ID);
        fw.dir[4 + 64..4 + 68].copy_from_slice(&size.to_be_bytes());
        assert_eq!(Pending::inspect(&mut fw).err(), Some(Refusal::Firmware));
    }
    for size in [7u32, 9u32] {
        let mut fw = Fw::assistant(ASSIST);
        fw.dir[4 + 64..4 + 68].copy_from_slice(&size.to_be_bytes());
        assert_eq!(Pending::inspect(&mut fw).err(), Some(Refusal::Firmware));
    }

    // Valid boundary: 55-char ASCII-graphic name + NUL and 256 total entries.
    let max_name = "e".repeat(55);
    let mut dir = 256u32.to_be_bytes().to_vec();
    let mut items = Vec::new();
    dir.extend(entry(4, 0x20, &max_name));
    items.push((0x20, b"1234".to_vec()));
    for i in 1..255u16 {
        let name = format!("etc/item-{i:03}");
        dir.extend(entry(0, 0x20 + i, &name));
    }
    dir.extend(entry(ID.len() as u32, 0x20 + 255, "opt/meow.workspace"));
    items.push((0x20 + 255, ID.as_bytes().to_vec()));
    let mut boundary = Fw {
        sig: *b"QEMU",
        dir,
        items,
        key: 0,
        pos: 0,
        saw_dir: false,
    };
    let ticket = admit(&mut boundary, true).unwrap().unwrap();
    assert!(ticket.mounted() && !ticket.assistant());
}

#[test]
fn two_pass_stability_refuses_any_change() {
    for change in 0..10 {
        let mut fw = Fw::from_items(&[
            ("etc/boot-fail-wait", 0x21, b"wait"),
            ("opt/meow.workspace", 0x22, ID.as_bytes()),
            ("opt/aios.assistant", 0x23, ASSIST.as_bytes()),
            ("opt/aios.boot", 0x24, b"desktop"),
        ]);
        let pending = Pending::inspect(&mut fw).unwrap();
        match change {
            0 => fw.item_mut(0x22)[11] = b'a',
            1 => fw.item_mut(0x22)[17] = b'G',
            2 => fw.item_mut(0x23)[7] = b'2',
            3 => fw.item_mut(0x24)[0] = b'D',
            4 => fw = Fw::project(ID),
            5 => fw.dir[0] = 1,
            6 => fw.dir[4 + 6] = 1,
            7 => fw.dir[4 + 64 + 5] = 0x24,
            8 => {
                // Move selector 0x22 -> 0x30 keeping the exact same payload.
                fw.dir[4 + 64 + 5] = 0x30;
                fw.items.iter_mut().find(|(k, _)| *k == 0x22).unwrap().0 = 0x30;
            }
            _ => fw = Fw::non_qemu([0xff; 4]),
        }
        assert_eq!(pending.confirm(&mut fw, true).err(), Some(Refusal::Changed));
    }

    // Non-QEMU becoming QEMU between passes is refused.
    let mut non_qemu = Fw::non_qemu([0xff; 4]);
    let p = Pending::inspect(&mut non_qemu).unwrap();
    assert_eq!(
        p.confirm(&mut Fw::memory_default(), true).err(),
        Some(Refusal::Changed)
    );

    // Selftest boot with no services on Pass 1 refuses if Pass 2 adds a service.
    let mut selftest = Fw::from_items(&[("opt/aios.boot", 0x21, b"selftest")]);
    let p = Pending::inspect(&mut selftest).unwrap();
    let mut mutated = Fw::from_items(&[
        ("opt/aios.boot", 0x21, b"selftest"),
        ("opt/meow.workspace", 0x22, ID.as_bytes()),
    ]);
    assert_eq!(p.confirm(&mut mutated, false).err(), Some(Refusal::Changed));

    // Legacy boot payload changing between Pass 1 and Pass 2 is refused.
    let mut legacy = Fw::from_items(&[("opt/aios.boot", 0x21, b"bogus")]);
    let p = Pending::inspect(&mut legacy).unwrap();
    legacy.item_mut(0x21)[0] = b'z';
    assert_eq!(p.confirm(&mut legacy, false).err(), Some(Refusal::Changed));
}

#[test]
fn bus_inventory_requires_sole_modern_virtio_blk_at_slot_5() {
    let mut checked = 0usize;
    let slot_pos = (SLOT * 8) as usize;
    for pos in 0..256 {
        if pos == slot_pos {
            continue;
        }
        for id in [BLOCK, LEGACY] {
            let mut port = Port::empty();
            port.ids[pos] = id;
            port.refuse(Refusal::Inventory);
            assert_eq!(port.opens, 0);
            checked += 1;
        }
    }
    for id in [LEGACY, 0, u32::MAX, 0x1042_1234, 0x1041_1af4] {
        let mut port = Port::empty();
        port.ids[slot_pos] = id;
        port.refuse(Refusal::Inventory);
        assert_eq!(port.opens, 0);
        checked += 1;
    }
    assert_eq!(checked, 515);
}

#[test]
fn repeated_inventory_rechecks_pre_and_post_attach() {
    for flip in 1..=512 {
        let mut port = Port::empty();
        port.flip = flip;
        port.refuse(Refusal::Inventory);
        assert_eq!(port.opens, 0);
    }
    for flip in [513, 553, 768, 769, 809, 1024] {
        let mut port = Port::new();
        port.flip = flip;
        port.refuse(Refusal::Inventory);
        assert_eq!(port.opens, 1);
        assert_eq!(port.counts.reads.load(SeqCst) > 0, flip > 768);
        assert_eq!(port.counts.dropped.load(SeqCst), 0);
    }
}

#[test]
fn attach_readonly_and_feature_refusals_leak_reserve_controller() {
    let mut empty = Port::empty();
    empty.refuse(Refusal::Attach);
    assert_eq!(empty.opens, 1);

    // Explicit read-only refusal before reading any sectors.
    let mut ro = Port::new();
    ro.unit.as_mut().unwrap().readonly = true;
    ro.refuse(Refusal::ReadOnly);
    assert_eq!(ro.opens, 1);
    assert_eq!(ro.counts.reads.load(SeqCst), 0);

    // Device flipping read-only mid-open is also refused explicitly as ReadOnly.
    let mut late_ro = Port::new();
    late_ro.unit.as_mut().unwrap().flip_readonly_on_read = Some(1);
    late_ro.refuse(Refusal::ReadOnly);
    assert_eq!(late_ro.opens, 1);
    assert!(late_ro.counts.reads.load(SeqCst) > 0);

    // Missing flush or mismatched geometry refused before reading any sectors.
    for case in 0..5 {
        let mut port = Port::new();
        let unit = port.unit.as_mut().unwrap();
        match case {
            0 => unit.size = 4096,
            1 => unit.size = 0,
            2 => unit.count -= 1,
            3 => unit.count += 1,
            _ => port.flush_ok = false,
        }
        port.refuse(Refusal::Features);
        assert_eq!(port.opens, 1);
        assert_eq!(port.counts.reads.load(SeqCst), 0);
    }
}

#[test]
fn wrong_label_wrong_user_and_corrupt_media_refused_without_formatting() {
    // Wrong volume label in firmware vs on disk.
    let mut port = Port::new();
    let ticket = admit(&mut Fw::project(OTHER_ID), true).unwrap().unwrap();
    assert_eq!(
        ticket.open(&mut port).err(),
        Some(Refusal::Volume(Fault::Identity))
    );
    assert_eq!(port.opens, 1);
    port.no_publish();

    // Wrong user ID on disk.
    let mut wrong_user = Port::with_fixture(LABEL, Session::workspace_user() + 1);
    wrong_user.refuse(Refusal::Volume(Fault::Identity));
    assert_eq!(wrong_user.opens, 1);

    // Unformatted blank disk is refused, never formatted.
    let mut blank = Port::new();
    blank.unit.as_mut().unwrap().data.fill(0);
    blank.refuse(Refusal::Volume(Fault::Identity));
    assert_eq!(blank.opens, 1);

    // Corrupted primary or backup label sectors.
    for pos in [0usize, 8, (SECTORS as usize - 1) * 512 + 8] {
        let mut p = Port::new();
        p.unit.as_mut().unwrap().data[pos] ^= 1;
        p.refuse(Refusal::Volume(Fault::Identity));
        assert_eq!(p.opens, 1);
    }

    // Corrupted active bank payload or both selectors lost.
    for pos in [3 * 512, 3 * 512 + 177, 174 * 512 - 1] {
        let mut p = Port::new();
        p.unit.as_mut().unwrap().data[pos] ^= 1;
        p.refuse(Refusal::Volume(Fault::Corrupt));
        assert_eq!(p.opens, 1);
    }
    let mut bad_selectors = Port::new();
    bad_selectors.unit.as_mut().unwrap().data[512] ^= 1;
    bad_selectors.unit.as_mut().unwrap().data[1024] ^= 1;
    bad_selectors.refuse(Refusal::Volume(Fault::Corrupt));
    assert_eq!(bad_selectors.opens, 1);

    // Read I/O error during open.
    let mut io_err = Port::new();
    io_err.unit.as_mut().unwrap().fail_read_at = Some(1);
    io_err.refuse(Refusal::Volume(Fault::Io));
    assert_eq!(io_err.opens, 1);
}

#[test]
fn admitted_project_with_assistant_commits_and_never_reclaims_controller() {
    let mut fw = Fw::both(ID, ASSIST);
    let ticket = admit(&mut fw, true).unwrap().unwrap();
    assert!(ticket.mounted());
    assert!(ticket.assistant());

    let mut port = Port::new();
    // Non-virtio-blk virtio devices (net, console, gpu) in other slots are allowed.
    port.ids[73] = 0x1041_1af4;
    port.ids[80] = 0x1043_1af4;
    port.ids[88] = 0x1050_1af4;

    let mut store = ticket.open(&mut port).unwrap().unwrap();
    assert_eq!((port.calls, port.opens), (1024, 1));
    port.no_publish();
    assert_eq!((store.version(), store.user()), (1, Session::workspace_user()));

    let mut vault = Vault::mount(Session::workspace_user(), &store.image().unwrap()).unwrap();
    let stamp = vault.draft().unwrap().0;
    vault.checkpoint(stamp, Some("Unified project")).unwrap();
    assert_eq!(store.commit(1, &vault.image()).unwrap(), 2);
    assert_eq!(port.counts.flushes.load(SeqCst), 4);
    assert_eq!(port.counts.writes.load(SeqCst), 173);

    drop(store);
    assert_eq!(port.counts.dropped.load(SeqCst), 0);
}
