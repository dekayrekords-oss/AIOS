//! Minimal service manager: registered service specs, start, health check and
//! bounded restart.
//!
//! A service is a spec (program, argv template, the exact capabilities it is
//! granted, a restart budget). Restarting re-installs *the same grants from
//! the spec* -- never more -- and bumps the service's restart epoch, which is
//! substituted into `{epoch}` in argv so peers can tell incarnations apart.
//! A service that keeps crashing stops at its budget and is left `Failed`
//! rather than restarted forever.
//!
//! For that promise to be implementable the spec's ports have to outlive an
//! incarnation, so a registration holds one reference (`ipc::port_pin`) per port
//! grant for as long as it is registered, and releases them when it is
//! unregistered. Without that pin the crash path makes the promise impossible:
//! reaping the dead service retires its handles, the last reference on its
//! request and reply ports goes with them, the lifetime table reclaims both
//! ports, and the restart's re-grant names a recycled id.
//!
//! Control-plane only: called from boot/test/shell context, not from a
//! syscall path, so the table is a single-owner structure (see `STATE`).

use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::cell::UnsafeCell;

use crate::ipc::{Handle, ObjectKind, Rights};
use crate::proc::{self, HandleGrant};
use crate::svcmgr_model::{next_epoch, restart_allowed, ServiceStatus};

pub const MAX_SERVICES: usize = 8;

#[derive(Clone, Copy)]
pub struct GrantSpec {
    pub kind: ObjectKind,
    pub object_id: u64,
    pub rights: Rights,
}

pub struct ServiceSpec {
    pub name: String,
    pub program: String,
    /// argv after the program name; `{epoch}` is replaced at each start.
    pub args: Vec<String>,
    pub grants: Vec<GrantSpec>,
    pub max_restarts: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Stopped,
    Running,
    /// Crashed more often than `max_restarts` allows; not restarted.
    Failed,
}

struct Entry {
    spec: ServiceSpec,
    // This is captured at publication. A PID reused before the next poll
    // cannot silently become this service.
    owner: Option<u64>,
    stopping: bool,
    handles: Vec<Handle>,
    /// Port ids this registration pins, one per port grant in `spec.grants`.
    pins: Vec<u64>,
    epoch: u16,
    restarts: u32,
    state: State,
}

struct Table(UnsafeCell<Vec<Entry>>);
// SAFETY: control-plane only; see the module doc.
unsafe impl Sync for Table {}
static STATE: Table = Table(UnsafeCell::new(Vec::new()));

fn table() -> &'static mut Vec<Entry> {
    // SAFETY: single control-plane owner.
    unsafe { &mut *STATE.0.get() }
}

fn find(name: &str) -> Option<&'static mut Entry> {
    table().iter_mut().find(|e| e.spec.name == name)
}

pub fn register(spec: ServiceSpec) -> Result<(), &'static str> {
    if table().iter().any(|e| e.spec.name == spec.name) {
        return Err("service already registered");
    }
    if table().len() >= MAX_SERVICES {
        return Err("service table full");
    }
    if spec.grants.len() > crate::ipc::MAX_HANDLES {
        return Err("service grant limit");
    }
    // Pin every port the spec grants *before* the entry exists, so a refusal
    // leaves nothing registered and nothing pinned. Roll back partially taken
    // pins on refusal: a half-pinned spec is a reference nobody owns.
    let mut pins: Vec<u64> = Vec::new();
    for g in spec.grants.iter().filter(|g| g.kind == ObjectKind::Port) {
        if let Err(e) = crate::ipc::port_pin(g.object_id) {
            crate::kprintln!(
                "svcmgr: register {} refused: port {} ({e})",
                spec.name,
                g.object_id
            );
            for id in &pins {
                crate::ipc::port_unpin(*id);
            }
            return Err("service port not found");
        }
        pins.push(g.object_id);
    }
    table().push(Entry {
        spec,
        owner: None,
        stopping: false,
        handles: Vec::new(),
        pins,
        epoch: 0,
        restarts: 0,
        state: State::Stopped,
    });
    Ok(())
}

/// Remove a service. It must not be running.
pub fn unregister(name: &str) -> Result<(), &'static str> {
    let idx = table()
        .iter()
        .position(|e| e.spec.name == name)
        .ok_or("no such service")?;
    if table()[idx].state == State::Running {
        return Err("service is running");
    }
    let e = table().remove(idx);
    // Last chance the pinned ports have at a reference: after this nothing does,
    // so a port no live handle names is reclaimed here rather than leaking.
    for id in &e.pins {
        crate::ipc::port_unpin(*id);
    }
    Ok(())
}

fn launch(e: &mut Entry) -> Result<u16, &'static str> {
    if e.epoch == u16::MAX {
        return Err("service epoch exhausted");
    }
    let epoch = next_epoch(e.epoch);
    let epoch_s = epoch.to_string();
    let args: Vec<String> = e
        .spec
        .args
        .iter()
        .map(|a| {
            if a == "{epoch}" {
                epoch_s.clone()
            } else {
                a.clone()
            }
        })
        .collect();
    let refs: Vec<&str> = args.iter().map(|a| a.as_str()).collect();
    let grants: Vec<HandleGrant> = e
        .spec
        .grants
        .iter()
        .map(|g| HandleGrant {
            kind: g.kind,
            object_id: g.object_id,
            rights: g.rights,
        })
        .collect();
    let (owner, handles) = proc::spawn_service(&e.spec.program, &refs, &grants)?;
    e.owner = Some(owner);
    e.stopping = false;
    e.handles = handles;
    e.epoch = epoch;
    e.state = State::Running;
    Ok(owner as u16)
}

/// Start a stopped service. Epoch 1 on the first start.
pub fn start(name: &str) -> Result<u16, &'static str> {
    let e = find(name).ok_or("no such service")?;
    if e.state == State::Running {
        return Err("service already running");
    }
    let pid = launch(e)?;
    e.restarts = 0;
    Ok(pid)
}

// Exit alone does not retire a service. A resident thread, an outstanding
// mapping or a refused reap keeps the registration and its pins reserved.
// External waiters may have already completed teardown.
fn retire(e: &mut Entry) -> Result<bool, &'static str> {
    let key = e.owner.ok_or("running service has no owner")?;
    match proc::service_status(key) {
        ServiceStatus::Alive if !e.stopping => return Ok(false),
        ServiceStatus::Alive => {
            proc::stop_service(key);
        }
        ServiceStatus::Pending => return Err("service cleanup pending"),
        ServiceStatus::Dead | ServiceStatus::Retired => {}
    }
    if proc::service_status(key) == ServiceStatus::Dead {
        proc::reap_service(key);
    }
    if proc::service_status(key) != ServiceStatus::Retired {
        return Err("service cleanup pending");
    }
    e.owner = None;
    e.handles.clear();
    Ok(true)
}

/// Retry unfinished cleanup before making any restart decision.
pub fn poll(name: &str) -> Result<State, &'static str> {
    let e = find(name).ok_or("no such service")?;
    if e.state != State::Running || !retire(e)? {
        return Ok(e.state);
    }
    if e.stopping {
        e.stopping = false;
        e.state = State::Stopped;
        return Ok(e.state);
    }
    if !restart_allowed(e.restarts, e.spec.max_restarts) {
        e.state = State::Failed;
        return Ok(State::Failed);
    }
    e.restarts += 1;
    match launch(e) {
        Ok(_) => Ok(State::Running),
        Err(r) => {
            // `Failed` is what a spent budget produces too, and the caller has no
            // way to tell the two apart from the returned state. The restart is
            // the step that used to fail in silence.
            crate::kprintln!("svcmgr: {name} restart refused: {r}");
            e.state = State::Failed;
            Ok(State::Failed)
        }
    }
}

/// Stop a running service (kill and reap).
pub fn stop(name: &str) -> Result<(), &'static str> {
    let e = find(name).ok_or("no such service")?;
    if e.owner.is_some() {
        // A failed stop must never turn into a crash restart on the next poll.
        e.stopping = true;
        retire(e)?;
    }
    e.stopping = false;
    e.state = State::Stopped;
    Ok(())
}

fn live_owner(e: &Entry) -> Option<u64> {
    e.owner.filter(|&key| !e.stopping && proc::service_status(key) == ServiceStatus::Alive)
}

/// Snapshot only. Every destructive operation revalidates the full identity.
pub fn owner_of(name: &str) -> Option<u64> {
    find(name).and_then(|e| live_owner(e))
}

pub fn pid_of(name: &str) -> Option<u16> {
    owner_of(name).map(|key| key as u16)
}
pub fn epoch_of(name: &str) -> Option<u16> {
    find(name).map(|e| e.epoch)
}
pub fn restarts_of(name: &str) -> Option<u32> {
    find(name).map(|e| e.restarts)
}
/// Handles installed in the service's own table at its current start.
pub fn handles_of(name: &str) -> Vec<Handle> {
    find(name)
        .filter(|e| live_owner(e).is_some())
        .map(|e| e.handles.clone())
        .unwrap_or_default()
}
