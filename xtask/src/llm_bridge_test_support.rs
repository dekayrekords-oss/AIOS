//! Host-only OS services for exercising the unmodified transport control flow.
//! Time, children and allocation are fakes; bridge rings and panel events are real.

use std::cell::RefCell;
use std::collections::BTreeMap;
use super::llm_bridge::{self, BridgeRegion, BridgeResponse};

macro_rules! log_message {
    ($($arg:tt)*) => {{ let _ = format_args!($($arg)*); }};
}
pub(crate) use log_message as kprintln;

#[derive(Default)]
struct System {
    now_ns: u64,
    clock_unavailable: bool,
    missing_binary: Option<&'static str>,
    max_regions: Option<usize>,
    refuse_phys_base: bool,
    refuse_spawn: Option<&'static str>,
    next_id: u64,
    next_pid: u16,
    bridge: Option<u64>,
    regions: BTreeMap<u64, Box<BridgeRegion>>,
    children: BTreeMap<u16, (String, Option<i64>)>,
    events: Vec<String>,
}

thread_local! {
    static SYSTEM: RefCell<System> = RefCell::new(System::default());
}

fn with_system<T>(f: impl FnOnce(&mut System) -> T) -> T {
    SYSTEM.with(|s| f(&mut s.borrow_mut()))
}

pub fn reset() {
    with_system(|s| {
        assert!(s.regions.is_empty());
        assert!(s.children.is_empty());
        *s = System::default();
    });
}

pub fn set_time(now_ns: u64) {
    with_system(|s| {
        assert!(now_ns >= s.now_ns, "fake clock must be monotonic");
        s.now_ns = now_ns;
    });
}

pub fn set_clock_available(available: bool) {
    with_system(|s| s.clock_unavailable = !available);
}

pub fn set_missing_binary(name: Option<&'static str>) {
    with_system(|s| s.missing_binary = name);
}

pub fn set_max_regions(limit: Option<usize>) {
    with_system(|s| s.max_regions = limit);
}

pub fn set_phys_base_available(available: bool) {
    with_system(|s| s.refuse_phys_base = !available);
}

pub fn set_refuse_spawn(name: Option<&'static str>) {
    with_system(|s| s.refuse_spawn = name);
}

pub fn exit(name: &str, code: i64) {
    with_system(|s| {
        let child = s.children.values_mut().find(|c| c.0 == name).unwrap();
        child.1 = Some(code);
    });
}

pub fn heartbeat() {
    with_system(|s| {
        let id = s.bridge.unwrap();
        s.regions.get_mut(&id).unwrap().header.helper_alive += 1;
    });
}

pub fn reply(response: &BridgeResponse) {
    with_system(|s| {
        let id = s.bridge.unwrap();
        assert!(llm_bridge::push_response(s.regions.get_mut(&id).unwrap(), response));
    });
}

pub fn forward_reply(response: &BridgeResponse) {
    with_system(|s| {
        let id = s.bridge.unwrap();
        let region = s.regions.get_mut(&id).unwrap();
        assert!(llm_bridge::push_response(region, response));
        region.header.responses_forwarded = region.header.responses_forwarded.wrapping_add(1);
    });
}

pub fn events() -> Vec<String> {
    with_system(|s| s.events.clone())
}

pub fn live_regions() -> usize {
    with_system(|s| s.regions.len())
}

pub fn live_children() -> usize {
    with_system(|s| s.children.len())
}

pub mod ipc {
    pub enum ObjectKind { Memory }
    #[derive(Clone, Copy)]
    pub struct Rights(u8);
    impl Rights {
        pub const READ: Self = Self(1);
        pub const WRITE: Self = Self(2);
        pub const fn union(self, other: Self) -> Self { Self(self.0 | other.0) }
    }
}

pub mod mm {
    pub mod shm_model {
        pub struct ResourceQuotas;
        impl ResourceQuotas {
            pub fn best_effort_default() -> Self { Self }
        }
    }
    pub mod shared_channel {
        use super::super::{with_system, llm_bridge};
        pub type RegionId = u64;
        pub fn create(_pages: u64) -> Result<RegionId, &'static str> {
            with_system(|s| {
                if let Some(limit) = s.max_regions {
                    if s.regions.len() >= limit {
                        return Err("region limit");
                    }
                }
                s.next_id += 1;
                // Every fake region has enough aligned storage for the bridge.
                let mut region: Box<llm_bridge::BridgeRegion> = Box::new(unsafe { core::mem::zeroed() });
                llm_bridge::init(&mut region);
                s.regions.insert(s.next_id, region);
                Ok(s.next_id)
            })
        }
        pub fn phys_base(id: RegionId) -> Option<u64> {
            with_system(|s| {
                if s.refuse_phys_base {
                    return None;
                }
                s.regions.get_mut(&id).map(|r| {
                    (&mut **r as *mut llm_bridge::BridgeRegion) as u64
                })
            })
        }
        pub fn release_handle_ref(id: RegionId) -> Result<(), &'static str> {
            with_system(|s| {
                assert!(s.children.is_empty(), "wait for children before freeing regions");
                assert!(s.regions.remove(&id).is_some());
                s.events.push(format!("release:{id}"));
                Ok(())
            })
        }
    }
}

pub mod embedded {
    pub fn find(name: &str) -> Option<()> {
        super::with_system(|s| if matches!(s.missing_binary, Some(m) if m == name) { None } else { Some(()) })
    }
}

pub mod arch { pub mod x86_64 { pub mod apic {
    pub fn tsc_hz() -> u64 {
        super::super::super::with_system(|s| if s.clock_unavailable { 0 } else { 1_000_000_000 })
    }
} } }

pub mod syscall {
    pub fn clock_ns_now() -> u64 {
        super::with_system(|s| if s.clock_unavailable { 0 } else { s.now_ns })
    }
}

pub mod proc {
    use super::{ipc, mm, with_system};
    pub struct HandleGrant {
        pub kind: ipc::ObjectKind,
        pub object_id: u64,
        pub rights: ipc::Rights,
    }
    pub enum SchedClass { BestEffort }
    pub fn spawn_with_grants(
        name: &str, _args: &[&str], grants: &[HandleGrant],
    ) -> Result<(u16, u64), &'static str> {
        with_system(|s| {
            if matches!(s.refuse_spawn, Some(m) if m == name) {
                return Err("spawn refused");
            }
            s.next_pid += 1;
            let pid = s.next_pid;
            s.children.insert(pid, (name.into(), None));
            s.events.push(format!("spawn:{name}"));
            if name == "llm_bridge" {
                s.bridge = Some(grants.last().unwrap().object_id);
            }
            Ok((pid, 0))
        })
    }
    pub fn spawn_with_grants_quotas_and_class(
        name: &str, args: &[&str], grants: &[HandleGrant], _quota: Option<()>,
        _class: SchedClass, _resources: mm::shm_model::ResourceQuotas,
    ) -> Result<(u16, u64), &'static str> {
        spawn_with_grants(name, args, grants)
    }
    pub fn reap(pid: u16) -> Option<i64> {
        with_system(|s| {
            let code = s.children.get(&pid)?.1?;
            s.children.remove(&pid);
            s.events.push(format!("reap:{pid}"));
            Some(code)
        })
    }
    pub fn terminate(pid: u16, code: i64) -> Result<(), &'static str> {
        with_system(|s| {
            s.children.get_mut(&pid).unwrap().1 = Some(code);
            s.events.push(format!("terminate:{pid}"));
            Ok(())
        })
    }
    pub fn wait(pid: u16) -> Result<i64, &'static str> {
        with_system(|s| {
            let (_, code) = s.children.remove(&pid).unwrap();
            s.events.push(format!("wait:{pid}"));
            Ok(code.unwrap())
        })
    }
}
