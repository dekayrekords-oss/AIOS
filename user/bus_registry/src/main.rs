#![no_std]
#![no_main]

//! AIOS Robotics Bus topic registry service (`ROBOTICS_BUS_SPEC.md` §6, §12 M4).
//!
//! A publisher registers `(name, schema_id, schema_version, kind, size)` and
//! hands the registry a `READ | GRANT` handle to its region.  A subscriber asks
//! by `(name, schema_version)`; the registry checks the read capability and the
//! schema, then mints a fresh `READ`-only handle **in the subscriber's own
//! handle table** and returns it together with the authoritative region size —
//! so a subscriber never has to trust the header for how many bytes it may map.
//!
//! ## Ports
//!
//! One request port is set up by whoever starts the service: the registry holds
//! `RECV`, and publishers/subscribers hold `SEND`. Each request uses a fresh,
//! launcher-announced reply port owned by the subscriber; it keeps `RECV` and
//! grants the registry `SEND`. The request
//! carries that port's id. Replies therefore cannot be consumed by a different
//! subscriber, and a failed send remains queued for retry rather than dropping a
//! granted region handle.
//!
//! The service is told the request port by **id** on argv, never by handle, and
//! asks the kernel for the handle it is actually entitled to with `ipc_lookup`.
//! A process without a grant finds nothing — the refusal is the capability model
//! working, not an error to work around.
//!
//! ## argv
//!
//! `bus_registry <request-port-id> - <capability-prefix|principal:<name>|->`
//!
//! The prefix gates which topics a subscriber may look up.  `robot` allows
//! every topic below `robot/`; `-` (or empty) allows all.  For the M2 workspace
//! a principal name gives exact-topic grants instead: `principal:m1_rt_ctrl`,
//! `principal:m1_ai_worker`, `principal:m2_world_projector` or
//! `principal:m2_llm_worker`.  The named modes check `m1::admit` / `m2::admit`
//! on every lookup in addition to the registry's prefix policy, so a longer
//! name below a granted topic is still denied.  The wiring and the
//! table/name/schema rules live in `aios_bus::registry`, which is host-tested;
//! this file is only the syscall plumbing.

use aios_bus::header::{Kind, Region};
use aios_bus::registry::{
    validate_registration, LookupError, Message, MsgType, ReadPolicy, RegisterError, Registry,
    Status, HEADER_LEN,
};
use aios_bus::schema::SchemaExpectation;
use aios_bus::sys::shm_info;
use aios_bus::{m1, m2};
use userlib::{
    getpid, handle_close, ipc_grant, ipc_last_sender, ipc_lookup, ipc_recv_deadline, ipc_send, out,
    out_dec, pid_live, shm_map, shm_unmap, sleep_ticks, RecvOutcome, SHM_PROT_READ, SHM_RIGHT_READ,
};

unsafe fn arg_str<'a>(argv: *const *const u8, idx: usize) -> &'a str {
    let p = *argv.add(idx);
    if p.is_null() {
        return "";
    }
    let mut len = 0usize;
    while len < 128 && *p.add(len) != 0 {
        len += 1;
    }
    let bytes = core::slice::from_raw_parts(p, len);
    core::str::from_utf8(bytes).unwrap_or("")
}

fn parse_u64(s: &str, default: u64) -> u64 {
    if s.is_empty() {
        return default;
    }
    let mut v = 0u64;
    for &b in s.as_bytes() {
        if !b.is_ascii_digit() {
            return default;
        }
        v = v.saturating_mul(10).saturating_add((b - b'0') as u64);
    }
    v
}

fn audit(msg_type: &str, name: &str) {
    out("bus_registry: ");
    out(msg_type);
    out(" ");
    out(name);
    out("\n");
}

/// How this registry instance authorizes lookups. Prefix mode is the legacy
/// argv form; named modes apply the host-tested exact-topic grant tables.
#[derive(Clone, Copy)]
enum Access {
    Prefix,
    M1(m1::Principal),
    M2(m2::Principal),
}

fn parse_access(arg: &str) -> Option<Access> {
    let name = arg.strip_prefix("principal:")?;
    Some(match name {
        "m1_rt_ctrl" => Access::M1(m1::Principal::RtCtrl),
        "m1_ai_worker" => Access::M1(m1::Principal::AiWorker),
        "m2_world_projector" => Access::M2(m2::Principal::WorldProjector),
        "m2_llm_worker" => Access::M2(m2::Principal::LlmWorker),
        _ => return None,
    })
}

fn permits_read(access: Access, name: &str) -> bool {
    match access {
        Access::Prefix => true,
        Access::M1(principal) => m1::admit(principal, name, m1::Right::Read),
        Access::M2(principal) => m2::admit(principal, name, m2::Right::Read),
    }
}

fn policy_for(access: Access, prefix: &str) -> ReadPolicy {
    match access {
        Access::Prefix if prefix.is_empty() || prefix == "-" => ReadPolicy::allow_all(),
        Access::Prefix => ReadPolicy::from_prefix(prefix),
        Access::M1(principal) => m1::read_policy(principal),
        Access::M2(principal) => m2::read_policy(principal),
    }
}

const MAX_PENDING_CLOSES: usize = 64;

struct PendingCloses {
    handles: [u64; MAX_PENDING_CLOSES],
    len: usize,
}

impl PendingCloses {
    const fn new() -> Self {
        Self {
            handles: [0; MAX_PENDING_CLOSES],
            len: 0,
        }
    }

    fn contains(&self, handle: u64) -> bool {
        self.handles[..self.len].contains(&handle)
    }

    fn push(&mut self, handle: u64) -> bool {
        if self.contains(handle) {
            return true;
        }
        if self.len == self.handles.len() {
            return false;
        }
        self.handles[self.len] = handle;
        self.len += 1;
        true
    }

    fn remove(&mut self, handle: u64) {
        if let Some(pos) = self.handles[..self.len]
            .iter()
            .position(|&queued| queued == handle)
        {
            self.handles.copy_within(pos + 1..self.len, pos);
            self.len -= 1;
        }
    }

    fn drain(&mut self) {
        while self.len != 0 {
            if handle_close(self.handles[0]) {
                self.handles.copy_within(1..self.len, 0);
                self.len -= 1;
            } else {
                break;
            }
        }
    }
}

fn close_checked(handle: u64, pending: &mut PendingCloses) {
    if handle == 0 {
        return;
    }
    if handle_close(handle) {
        pending.remove(handle);
    } else if !pending.push(handle) {
        out("bus_registry: close retry queue full\n");
    }
}

const MAX_PENDING_REPLIES: usize = 16;

#[derive(Clone, Copy)]
struct PendingReply {
    port_id: u64,
    port: u64,
    /// The requester that can receive this reply. Its death makes either a
    /// successful or status reply undeliverable.
    recipient: Option<u64>,
    /// Whether this reply carries a freshly granted region handle.
    granted: bool,
    bytes: [u8; 256],
    len: usize,
}

struct PendingReplies {
    request: u64,
    slots: [Option<PendingReply>; MAX_PENDING_REPLIES],
}

impl PendingReplies {
    const fn new(request: u64) -> Self {
        Self {
            request,
            slots: [None; MAX_PENDING_REPLIES],
        }
    }

    fn reserve_port(&mut self, port_id: u64) -> Option<(usize, u64)> {
        if port_id == 0 {
            return None;
        }
        let port = ipc_lookup(port_id)?;
        // The request endpoint is receive-only. Naming it as a reply must not
        // turn a permanent send refusal into a slot that can never drain.
        if port == self.request {
            return None;
        }
        // One request owns one reply port. Do not let a second in-flight request
        // alias a reply that is already waiting for its first recipient.
        if self
            .slots
            .iter()
            .flatten()
            .any(|pending| pending.port_id == port_id)
        {
            return None;
        }
        let idx = self.slots.iter().position(|slot| slot.is_none())?;
        Some((idx, port))
    }

    fn store(
        &mut self,
        idx: usize,
        port_id: u64,
        port: u64,
        recipient: Option<u64>,
        granted: bool,
        bytes: &[u8],
    ) {
        let mut buf = [0u8; 256];
        buf[..bytes.len()].copy_from_slice(bytes);
        self.slots[idx] = Some(PendingReply {
            port_id,
            port,
            recipient,
            granted,
            bytes: buf,
            len: bytes.len(),
        });
    }

    fn cancel(&mut self, idx: usize, closes: &mut PendingCloses) {
        if let Some(reply) = self.slots[idx].take() {
            close_checked(reply.port, closes);
        }
    }

    fn attempt(&mut self, idx: usize, closes: &mut PendingCloses) -> bool {
        let Some(reply) = self.slots[idx] else {
            return false;
        };
        if ipc_send(reply.port, &reply.bytes[..reply.len]).is_some() {
            close_checked(reply.port, closes);
            self.slots[idx] = None;
            true
        } else {
            if let Some(recipient) = reply.recipient {
                if pid_live(recipient) == Some(false) {
                    // Process reap has already closed any granted region handle.
                    // No recipient can consume this reply, so release the
                    // registry's reply-port handle and drop it.
                    close_checked(reply.port, closes);
                    self.slots[idx] = None;
                }
            }
            false
        }
    }

    fn has_pending_grants(&self) -> bool {
        self.slots.iter().flatten().any(|reply| reply.granted)
    }

    fn drain(&mut self, closes: &mut PendingCloses) {
        for idx in 0..self.slots.len() {
            if self.slots[idx].is_some() {
                let _ = self.attempt(idx, closes);
            }
        }
    }
}

fn queue_status(
    msg: &Message,
    name: &str,
    status: Status,
    idx: usize,
    port: u64,
    recipient: Option<u64>,
    replies: &mut PendingReplies,
    closes: &mut PendingCloses,
) {
    let mut out_msg = Message::blank(MsgType::LookupReply);
    out_msg.status = status;
    out_msg.set_name(name);
    let mut buf = [0u8; 256];
    if let Some(n) = out_msg.encode(&mut buf) {
        replies.store(idx, msg.reply_port, port, recipient, false, &buf[..n]);
        let _ = replies.attempt(idx, closes);
    } else {
        replies.cancel(idx, closes);
    }
}

fn reply_status(
    msg: &Message,
    name: &str,
    status: Status,
    recipient: Option<u64>,
    replies: &mut PendingReplies,
    closes: &mut PendingCloses,
) {
    let Some((idx, port)) = replies.reserve_port(msg.reply_port) else {
        return;
    };
    queue_status(msg, name, status, idx, port, recipient, replies, closes);
}

/// Close a handle that was granted for a registration request that we are
/// refusing, provided the handle is not one of the registry's own ports or
/// already owned by an active topic in `reg`.
fn close_refused_handle(
    reg: &Registry,
    protected: &[u64],
    handle: u64,
    owned: bool,
    closes: &mut PendingCloses,
) {
    if owned && handle != 0 && !protected.contains(&handle) && !reg.contains_handle(handle) {
        close_checked(handle, closes);
    }
}

/// A publisher asks to be recorded.  The region is validated *before* it is
/// stored: the granted handle is mapped read-only and attached with the size
/// and kind the publisher claims, and the header's schema must match the
/// record. A region that fails any of that is refused and nothing is stored.
/// Its granted handle is closed only when the header proves the same writer as
/// the live sender; an unauthenticated handle is left untouched.
fn handle_register(
    reg: &mut Registry,
    msg: &Message,
    protected: &[u64],
    sender: Option<u64>,
    closes: &mut PendingCloses,
) {
    let Some(sender_id) = sender.filter(|&id| id != u64::MAX) else {
        audit("denied(no sender)", "");
        return;
    };
    let Some(name) = msg.name_str() else {
        close_refused_handle(reg, protected, msg.handle, false, closes);
        out("bus_registry: register with invalid utf-8 name\n");
        return;
    };
    if msg.handle == 0 {
        audit("refused(null handle)", name);
        return;
    };
    if protected.contains(&msg.handle) || reg.contains_handle(msg.handle) {
        audit("refused(duplicate handle)", name);
        return;
    }
    let Some(kind) = Kind::from_raw(msg.kind) else {
        close_refused_handle(reg, protected, msg.handle, false, closes);
        audit("refused(unknown kind)", name);
        return;
    };
    if let Err(why) = validate_registration(name, kind, msg.region_size) {
        close_refused_handle(reg, protected, msg.handle, false, closes);
        match why {
            RegisterError::InvalidName => audit("refused(bad name)", name),
            RegisterError::InvalidKind => audit("refused(pool unsupported)", name),
            RegisterError::InvalidSize => audit("refused(bad size)", name),
            RegisterError::DuplicateHandle => audit("refused(duplicate handle)", name),
            RegisterError::TableFull => audit("refused(table full)", name),
            RegisterError::AdmissionFull => audit("refused(sender admission full)", name),
            RegisterError::Unauthorized => audit("refused(writer mismatch)", name),
            RegisterError::StaleEpoch => audit("refused(stale writer epoch)", name),
        }
        return;
    }

    // The publisher's claimed size is not authoritative. Query the kernel
    // before attaching the header, and record the real size for subscribers.
    let actual_size = match shm_info(msg.handle) {
        Ok(size) => size as u64,
        Err(_) => {
            close_refused_handle(reg, protected, msg.handle, false, closes);
            audit("refused(unqueryable handle)", name);
            return;
        }
    };
    if msg.region_size != actual_size {
        close_refused_handle(reg, protected, msg.handle, false, closes);
        audit("refused(region size mismatch)", name);
        return;
    }

    // Validate the region the publisher granted us. Map it read-only, check
    // the header declares the same kind/schema and fits the claimed size, then
    // unmap (the handle stays if accepted, we need it to grant onward).
    let mut writer = None;
    let cleanup_ok;
    let valid = match shm_map(msg.handle, 0, SHM_PROT_READ) {
        Some(base) => {
            let verdict = unsafe {
                Region::attach(base as *mut u8, actual_size as usize, kind).and_then(|region| {
                    let layout = region.layout();
                    if layout.writer_id == 0 || layout.writer_id != (sender_id & 0xFFFF) {
                        return Err(aios_bus::header::Error::SchemaMismatch);
                    }
                    writer = Some((layout.writer_id, layout.writer_epoch));
                    if layout.schema_id == msg.schema_id
                        && layout.schema_version == msg.schema_version
                    {
                        Ok(())
                    } else {
                        Err(aios_bus::header::Error::SchemaMismatch)
                    }
                })
            };
            cleanup_ok = if shm_unmap(msg.handle) {
                true
            } else {
                // A retained unmap makes the handle retryable, but it must not
                // become a registered topic: closing it would invalidate the
                // table entry. Close only after the header proved ownership.
                if writer.is_some() {
                    close_checked(msg.handle, closes);
                }
                false
            };
            cleanup_ok && verdict.is_ok()
        }
        None => {
            close_refused_handle(reg, protected, msg.handle, false, closes);
            audit("refused(unmappable handle)", name);
            return;
        }
    };
    if !valid {
        // If unmap already failed, an owned handle is closed/queued above and an
        // unauthenticated handle must be left alone. Otherwise apply the normal
        // writer-authenticated refusal cleanup here.
        if cleanup_ok {
            close_refused_handle(reg, protected, msg.handle, writer.is_some(), closes);
        }
        audit("refused(region header mismatch or unmap cleanup)", name);
        return;
    }
    let Some((writer_id, writer_epoch)) = writer else {
        return;
    };
    let allow_takeover = match reg.owner(name) {
        Some((old_sender, _, _)) if old_sender != sender_id => pid_live(old_sender) == Some(false),
        _ => false,
    };

    match reg.register_owned(
        name,
        msg.schema_id,
        msg.schema_version,
        kind,
        actual_size,
        msg.handle,
        sender_id,
        writer_id,
        writer_epoch,
        allow_takeover,
    ) {
        Ok(replaced) => {
            if let Some(old_handle) = replaced {
                close_checked(old_handle, closes);
            }
            out("bus_registry: registered ");
            out(name);
            out(" size=");
            out_dec(actual_size);
            out("\n");
        }
        Err(_) => {
            close_refused_handle(reg, protected, msg.handle, true, closes);
            audit("refused(register failed)", name);
        }
    }
}

/// A publisher removes a topic it still owns.
fn handle_unregister(
    reg: &mut Registry,
    msg: &Message,
    sender: Option<u64>,
    closes: &mut PendingCloses,
) {
    let Some(name) = msg.name_str() else {
        return;
    };
    let Some(sender_id) = sender.filter(|&id| id != u64::MAX) else {
        return;
    };
    match reg.unregister_owned(name, sender_id, msg.handle, msg.region_size) {
        Ok(handle) => {
            close_checked(handle, closes);
            audit("unregistered", name);
        }
        Err(_) => audit("refused(unregister)", name),
    }
}

/// A subscriber asks for read access.  Policy and schema are checked against
/// the table; on success a `READ`-only handle is minted in the subscriber's
/// table and its value plus the authoritative size is the reply.
fn handle_lookup(
    reg: &Registry,
    access: Access,
    msg: &Message,
    sender: Option<u64>,
    replies: &mut PendingReplies,
    closes: &mut PendingCloses,
) {
    let Some(name) = msg.name_str() else {
        return;
    };
    // Named modes are exact: the registry policy may be prefix-shaped, but a
    // longer name under a granted topic must not inherit the grant.
    if !permits_read(access, name) {
        audit("denied(principal)", name);
        reply_status(msg, name, Status::Denied, sender, replies, closes);
        return;
    }
    let expected = SchemaExpectation::new(msg.schema_id, msg.schema_version);
    match reg.lookup(name, expected) {
        Ok(found) => {
            let Some(subscriber) = sender else {
                audit("denied(no sender)", name);
                reply_status(msg, name, Status::Denied, sender, replies, closes);
                return;
            };
            // Reserve the reply path before granting so a full queue or missing
            // reply capability cannot leave an untracked handle in the target.
            let Some((idx, port)) = replies.reserve_port(msg.reply_port) else {
                audit("refused(reply unavailable)", name);
                reply_status(msg, name, Status::GrantFailed, sender, replies, closes);
                return;
            };
            let mut reply_msg = Message::blank(MsgType::LookupReply);
            reply_msg.status = Status::Ok;
            reply_msg.set_name(name);
            reply_msg.kind = found.kind as u32;
            reply_msg.schema_id = found.schema_id;
            reply_msg.schema_version = found.schema_version;
            reply_msg.region_size = found.size;
            let mut buf = [0u8; 256];
            let Some(n) = reply_msg.encode(&mut buf) else {
                replies.cancel(idx, closes);
                audit("refused(reply encoding failed)", name);
                return;
            };
            let mut header = [0u8; HEADER_LEN];
            header.copy_from_slice(&buf[..HEADER_LEN]);
            match ipc_grant(found.handle, subscriber, SHM_RIGHT_READ) {
                Some(handle) => {
                    // The preflight above guarantees the buffer shape; only the
                    // fixed-width handle field changes after the grant.
                    Message::write_encoded_handle(&mut header, handle);
                    buf[..HEADER_LEN].copy_from_slice(&header);
                    replies.store(idx, msg.reply_port, port, Some(subscriber), true, &buf[..n]);
                    let _ = replies.attempt(idx, closes);
                    out("bus_registry: granted ");
                    out(name);
                    out(" size=");
                    out_dec(found.size);
                    out("\n");
                }
                None => {
                    audit("refused(grant failed)", name);
                    queue_status(
                        msg,
                        name,
                        Status::GrantFailed,
                        idx,
                        port,
                        Some(subscriber),
                        replies,
                        closes,
                    );
                }
            }
        }
        Err(LookupError::NotFound) => {
            audit("miss(not found)", name);
            reply_status(msg, name, Status::NotFound, sender, replies, closes);
        }
        Err(LookupError::SchemaMismatch) => {
            audit("refused(schema mismatch)", name);
            reply_status(msg, name, Status::SchemaMismatch, sender, replies, closes);
        }
        Err(LookupError::Denied) => {
            audit("denied(capability)", name);
            reply_status(msg, name, Status::Denied, sender, replies, closes);
        }
    }
}

#[no_mangle]
pub extern "C" fn prog_main(argc: isize, argv: *const *const u8) -> isize {
    if argc < 3 {
        out("bus_registry: usage: <request-port> <reply-port|-> <cap-prefix|->\n");
        return 2;
    }
    let request_port = parse_u64(unsafe { arg_str(argv, 1) }, 0);
    let reply_arg = unsafe { arg_str(argv, 2) };
    let prefix = if argc > 3 {
        unsafe { arg_str(argv, 3) }
    } else {
        ""
    };
    if request_port == 0 {
        out("bus_registry: request port id must be non-zero\n");
        return 2;
    }
    if reply_arg != "-" {
        out("bus_registry: per-request reply ports are required\n");
        return 2;
    }

    let Some(request) = ipc_lookup(request_port) else {
        out("bus_registry: request port not granted\n");
        return 3;
    };
    let protected_handles = [request];

    let access = match parse_access(prefix) {
        Some(access) => access,
        None if prefix.starts_with("principal:") => {
            out("bus_registry: unknown principal\n");
            return 2;
        }
        None => Access::Prefix,
    };
    let policy = policy_for(access, prefix);
    let mut registry = Registry::with_policy(policy);
    let mut replies = PendingReplies::new(request);
    let mut closes = PendingCloses::new();

    out("bus_registry: ready pid=");
    out_dec(getpid());
    out("\n");

    let mut buf = [0u8; 256];
    loop {
        closes.drain();
        replies.drain(&mut closes);
        let n = match ipc_recv_deadline(request, &mut buf, 10) {
            RecvOutcome::Message(n) => n,
            RecvOutcome::TimedOut => continue,
            RecvOutcome::Failed => {
                if replies.has_pending_grants() {
                    // Exiting now would strand a granted region handle in a
                    // live subscriber that never received its reply. Keep the
                    // service alive until delivery or subscriber death resolves
                    // every such pending grant.
                    sleep_ticks(1);
                    continue;
                }
                out("bus_registry: request port closed\n");
                break;
            }
        };
        // Capture the sender before any further syscall; the kernel records it
        // at receive time.
        let sender = ipc_last_sender();
        let Some(msg) = Message::decode(&buf[..n]) else {
            out("bus_registry: dropping malformed message\n");
            continue;
        };
        match msg.msg_type {
            MsgType::Register => {
                handle_register(&mut registry, &msg, &protected_handles, sender, &mut closes)
            }
            MsgType::Lookup => {
                handle_lookup(&registry, access, &msg, sender, &mut replies, &mut closes)
            }
            MsgType::Unregister => handle_unregister(&mut registry, &msg, sender, &mut closes),
            _ => out("bus_registry: ignoring unexpected message type\n"),
        }
    }
    replies.drain(&mut closes);
    closes.drain();
    0
}
