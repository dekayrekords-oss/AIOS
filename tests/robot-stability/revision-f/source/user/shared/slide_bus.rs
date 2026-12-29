//! Application-private versioned Latest topics. Only the originator of each
//! topic receives WRITE. The bootstrap process has already exited before attach.
use crate::slide_page::{Window, MODEL_TTL, MS, SENSOR_TTL};
use aios_bus::{
    sys::{self, Mapping},
    Kind, LatestPublisher, LatestSample, Region, SchemaExpectation,
};
use userlib::{SHM_PROT_READ, SHM_PROT_RW};

pub const CDR: u64 = 0x534c_4944_4543_4452;
pub const ADVICE: u64 = 0x534c_4944_4541_4931;

pub fn args<const N: usize>(argc: isize, argv: *const *const u8) -> Result<[u64; N], isize> {
    if argc != N as isize + 2 {
        return Err(21);
    }
    let mut ids = [0; N];
    for i in 0..N {
        // As for the existing coexist modes, the runtime owns argv for main.
        let value = crate::parse_u64(unsafe { crate::arg_str(argv, i + 2) }).ok_or(22isize)?;
        if ids[..i].contains(&value) {
            return Err(23);
        }
        ids[i] = value;
    }
    Ok(ids)
}
pub fn initialize(id: u64, topic: u64) -> Result<(), isize> {
    let map = Mapping::map(id, SHM_PROT_RW).map_err(|_| 24isize)?;
    let ttl = match topic {
        CDR => SENSOR_TTL,
        ADVICE => MODEL_TTL,
        _ => return Err(24),
    };
    let cfg = aios_bus::Config::latest(topic, 1, 128).with_max_age_ns(ttl);
    // No other grant is sent until the initializer is reaped.
    unsafe { Region::init(map.base(), map.mapped_len(), cfg) }.map_err(|_| 25isize)?;
    Ok(())
}

pub struct Tx {
    pub socket: LatestPublisher,
    _map: Mapping,
}
impl Tx {
    pub fn attach(id: u64, topic: u64) -> Result<Self, isize> {
        let map = Mapping::map(id, SHM_PROT_RW).map_err(|_| 26isize)?;
        // These are dedicated latest-value grants. Keep map until socket drops.
        let region = unsafe { Region::attach(map.base(), map.mapped_len(), Kind::Latest) }
            .map_err(|_| 27isize)?;
        let l = region.layout();
        if l.schema_id != topic || l.schema_version != 1 || l.slot_size != 128 {
            return Err(28);
        }
        let socket = unsafe { LatestPublisher::new(region) }.map_err(|_| 29isize)?;
        Ok(Self { socket, _map: map })
    }
}
pub fn subscriber(id: u64, topic: u64) -> Result<sys::LatestSubscriber, isize> {
    // The SDK bounds header-derived lengths against SYS_SHM_INFO.
    unsafe { sys::LatestSubscriber::open(id, Some(SchemaExpectation::new(topic, 1))) }
        .map_err(|_| 30isize)
}
pub fn newest<const N: usize>(
    rx: &sys::LatestSubscriber,
    now: u64,
    b: &mut [u8; N],
) -> Result<Option<aios_bus::SampleInfo>, isize> {
    match rx.latest(now, b) {
        Ok(LatestSample::Fresh(i)) if i.len == N && i.seq > 0 => Ok(Some(i)),
        Ok(LatestSample::None | LatestSample::Stale { .. })
        | Err(aios_bus::Error::RetryExhausted) => Ok(None),
        _ => Err(31),
    }
}
pub struct Lease {
    map: Mapping,
    pub arm: u64,
    pub end: u64,
    pub lab: bool,
}
fn window(map: &Mapping) -> Result<&Window, isize> {
    // The control window never grants write access to either user process.
    unsafe { Window::mapped(map.base() as usize, map.mapped_len()) }.ok_or(32)
}
impl Lease {
    pub fn open(id: u64, signal_ready: impl FnOnce()) -> Result<Self, isize> {
        Self::open_with_wait(id, signal_ready, |_, _| userlib::sleep_ticks(1))
    }
    // Only the wait is replaceable. The same validated read admits every
    // worker and no hint shortens the absolute or iteration guard.
    pub fn open_with_wait(
        id: u64, signal_ready: impl FnOnce(), mut wait: impl FnMut(u64, Option<u64>),
    ) -> Result<Self, isize> {
        let map = Mapping::map(id, SHM_PROT_READ).map_err(|_| 33isize)?;
        window(&map)?;
        signal_ready();
        // The BSP releases both leases only after both mappings have
        // reported ready. Even a failed starting BSP cannot wait forever.
        let until = sys::clock_ns().saturating_add(4000 * MS);
        let mut left = 20_000;
        let (arm, end, lab) = loop {
            let now = sys::clock_ns();
            if now == 0 || now >= until || left == 0 {
                return Err(34);
            }
            left -= 1;
            let mut pending = None;
            if let Some([arm, end, lab, stop]) = window(&map)?.read() {
                if end <= now || lab > 1 || stop != 0 {
                    return Err(35);
                }
                if arm != 0 {
                    if end <= arm || end - arm > 7_200_000 * MS {
                        return Err(35);
                    }
                    break (arm, end, lab);
                }
                if lab == 1 {
                    pending = Some(end);
                }
            }
            wait(now, pending);
        };
        Ok(Self {
            map,
            arm,
            end,
            lab: lab == 1,
        })
    }
    pub fn servo(&self) -> bool {
        self.lab && self.end.checked_sub(self.arm)==Some(crate::slide_page::SERVO_NS)
    }
    pub fn live(&self, now: u64) -> bool {
        now > 0
            && now < self.end
            && window(&self.map).ok().and_then(Window::read)
                == Some([self.arm, self.end, self.lab as u64, 0])
    }
}
