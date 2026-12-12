//! The topic registry: the table a publisher registers into and a subscriber
//! looks a topic up in (`ROBOTICS_BUS_SPEC.md` §6, §12 M4).
//!
//! This module is the syscall-free half of the registry service.  It owns the
//! name rules, the table, the capability check and the request/reply wire
//! format, so every rule the service enforces on a real port can be exercised
//! by a host test.  The service binary (`user/bus_registry`) adds only the
//! `SYS_IPC_*` / `SYS_SHM_MAP` / `SYS_IPC_GRANT` calls around it.
//!
//! ## Why the registry hands out the size
//!
//! `SYS_SHM_INFO` returns the kernel-authoritative region size. The service
//! refuses publisher claims larger than that mapping, validates header geometry
//! against the claim, and records the kernel size for subscribers. A subscriber
//! can therefore use `aios_bus::sys::LatestSubscriber::open_sized` without
//! trusting publisher-controlled length fields.

use crate::header::{Kind, HEADER_PAGE, MAX_REGION_BYTES};
use crate::schema::{self, SchemaExpectation};

/// How many topics one registry holds.  A v0 registry is small on purpose;
/// the spec's "raise the handle table or let one handle name a bundle"
/// decision (§12) is out of scope here.
pub const MAX_TOPICS: usize = 16;
/// Maximum distinct topics one kernel-stamped sender may register.
pub const MAX_TOPICS_PER_SENDER: usize = 4;

/// Longest topic name the registry accepts.
///
/// The spec's wire policy cap is [`crate::schema::MAX_TOPIC_NAME`] (255), but a
/// registration travels in one IPC message, and an IPC message is capped at
/// 256 bytes total.  The fixed header below is 48 bytes, so the name the
/// registry can carry and store is bounded well below 255.  Names longer than
/// this are refused rather than truncated.
pub const MAX_NAME: usize = 128;

/// Largest registration message: fixed header plus the longest stored name.
/// Well under the kernel's `MAX_MSG_SIZE` (256).
pub const MAX_MSG: usize = HEADER_LEN + MAX_NAME;

/// How many capability patterns one policy may hold.
pub const MAX_CAPS: usize = 4;

/// Fixed size of the request/reply header, before the name bytes.
pub const HEADER_LEN: usize = 48;

// ── Wire format ─────────────────────────────────────────────────────────────

/// Message type tag, byte 0 of every message.
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MsgType {
    /// Publisher → registry: "this topic exists, here is its granted handle
    /// and its byte size."
    Register = 1,
    /// Subscriber → registry: "grant me a read-only handle for this topic."
    Lookup = 2,
    /// Registry → publisher: registration accepted or refused.
    RegisterReply = 3,
    /// Registry → subscriber: the granted handle and the authoritative size.
    LookupReply = 4,
    /// Publisher → registry: remove a topic owned by this sender.
    Unregister = 5,
}

impl MsgType {
    pub const fn from_raw(raw: u8) -> Option<MsgType> {
        match raw {
            1 => Some(MsgType::Register),
            2 => Some(MsgType::Lookup),
            3 => Some(MsgType::RegisterReply),
            4 => Some(MsgType::LookupReply),
            5 => Some(MsgType::Unregister),
            _ => None,
        }
    }
}

/// Reply status, byte 1 of every message.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Status {
    Ok,
    NotFound,
    SchemaMismatch,
    BadRequest,
    Denied,
    GrantFailed,
}

impl Status {
    pub const fn from_raw(raw: u8) -> Option<Status> {
        match raw {
            0 => Some(Status::Ok),
            1 => Some(Status::NotFound),
            2 => Some(Status::SchemaMismatch),
            3 => Some(Status::BadRequest),
            4 => Some(Status::Denied),
            5 => Some(Status::GrantFailed),
            _ => None,
        }
    }

    pub const fn as_raw(self) -> u8 {
        match self {
            Status::Ok => 0,
            Status::NotFound => 1,
            Status::SchemaMismatch => 2,
            Status::BadRequest => 3,
            Status::Denied => 4,
            Status::GrantFailed => 5,
        }
    }
}

// Fixed header offsets (little-endian, naturally aligned).
const OFF_TYPE: usize = 0;
const OFF_STATUS: usize = 1;
const OFF_NAME_LEN: usize = 2;
const OFF_KIND: usize = 4;
const OFF_SCHEMA_ID: usize = 8;
const OFF_SCHEMA_VERSION: usize = 16;
const OFF_RESERVED: usize = 20;
const OFF_SIZE: usize = 24;
const OFF_HANDLE: usize = 32;
const OFF_REPLY_PORT: usize = 40;
const OFF_NAME: usize = HEADER_LEN;

/// One registry message: a request or a reply.  `name` is a fixed buffer so
/// decoding never allocates.
#[derive(Clone, Copy, Debug)]
pub struct Message {
    pub msg_type: MsgType,
    pub status: Status,
    /// Topic kind for register/reply messages (`1` latest, `2` ring); `0`
    /// otherwise.  Carried as a raw `u32` so a malformed value can be refused
    /// by the receiver instead of being trusted into an enum.
    pub kind: u32,
    pub schema_id: u64,
    pub schema_version: u32,
    pub region_size: u64,
    pub handle: u64,
    pub reply_port: u64,
    pub name: [u8; MAX_NAME],
    pub name_len: usize,
}

impl Message {
    pub const fn blank(msg_type: MsgType) -> Message {
        Message {
            msg_type,
            status: Status::Ok,
            kind: 0,
            schema_id: 0,
            schema_version: 0,
            region_size: 0,
            handle: 0,
            reply_port: 0,
            name: [0u8; MAX_NAME],
            name_len: 0,
        }
    }

    /// Set the topic name.  Returns false if it is longer than [`MAX_NAME`].
    pub fn set_name(&mut self, name: &str) -> bool {
        let bytes = name.as_bytes();
        if bytes.len() > MAX_NAME {
            return false;
        }
        self.name = [0u8; MAX_NAME];
        self.name[..bytes.len()].copy_from_slice(bytes);
        self.name_len = bytes.len();
        true
    }

    pub fn name_str(&self) -> Option<&str> {
        core::str::from_utf8(&self.name[..self.name_len]).ok()
    }

    /// Serialise into `buf`; returns the message length, or `None` if the name
    /// or buffer cannot carry it.
    pub fn encode(&self, buf: &mut [u8]) -> Option<usize> {
        if self.name_len > MAX_NAME {
            return None;
        }
        let total = HEADER_LEN + self.name_len;
        if buf.len() < total {
            return None;
        }
        buf[OFF_TYPE] = self.msg_type as u8;
        buf[OFF_STATUS] = self.status.as_raw();
        buf[OFF_NAME_LEN..OFF_NAME_LEN + 2].copy_from_slice(&(self.name_len as u16).to_le_bytes());
        buf[OFF_KIND..OFF_KIND + 4].copy_from_slice(&self.kind.to_le_bytes());
        buf[OFF_SCHEMA_ID..OFF_SCHEMA_ID + 8].copy_from_slice(&self.schema_id.to_le_bytes());
        buf[OFF_SCHEMA_VERSION..OFF_SCHEMA_VERSION + 4]
            .copy_from_slice(&self.schema_version.to_le_bytes());
        buf[OFF_RESERVED..OFF_RESERVED + 4].copy_from_slice(&0u32.to_le_bytes());
        buf[OFF_SIZE..OFF_SIZE + 8].copy_from_slice(&self.region_size.to_le_bytes());
        buf[OFF_HANDLE..OFF_HANDLE + 8].copy_from_slice(&self.handle.to_le_bytes());
        buf[OFF_REPLY_PORT..OFF_REPLY_PORT + 8].copy_from_slice(&self.reply_port.to_le_bytes());
        buf[OFF_NAME..total].copy_from_slice(&self.name[..self.name_len]);
        Some(total)
    }

    /// Replace the handle field in an already encoded message.
    ///
    /// Registry lookups preflight the fixed-size reply before minting a handle
    /// in the subscriber's table, then patch the freshly granted handle into
    /// those same bytes. This keeps the grant and its reply atomic from the
    /// service's perspective: no fallible serialization step follows the grant.
    pub fn write_encoded_handle(buf: &mut [u8; HEADER_LEN], handle: u64) {
        buf[OFF_HANDLE..OFF_HANDLE + 8].copy_from_slice(&handle.to_le_bytes());
    }

    /// Parse a message.  Returns `None` for any truncation, a bad type/status,
    /// an over-long name, or a reserved word that is not zero.
    pub fn decode(buf: &[u8]) -> Option<Message> {
        if buf.len() < HEADER_LEN {
            return None;
        }
        let msg_type = MsgType::from_raw(buf[OFF_TYPE])?;
        let status = Status::from_raw(buf[OFF_STATUS])?;
        let name_len = u16::from_le_bytes([buf[OFF_NAME_LEN], buf[OFF_NAME_LEN + 1]]) as usize;
        if name_len > MAX_NAME || HEADER_LEN + name_len > buf.len() {
            return None;
        }
        if u32::from_le_bytes(buf[OFF_RESERVED..OFF_RESERVED + 4].try_into().ok()?) != 0 {
            return None;
        }
        let mut name = [0u8; MAX_NAME];
        name[..name_len].copy_from_slice(&buf[OFF_NAME..OFF_NAME + name_len]);
        Some(Message {
            msg_type,
            status,
            kind: u32::from_le_bytes(buf[OFF_KIND..OFF_KIND + 4].try_into().ok()?),
            schema_id: u64::from_le_bytes(buf[OFF_SCHEMA_ID..OFF_SCHEMA_ID + 8].try_into().ok()?),
            schema_version: u32::from_le_bytes(
                buf[OFF_SCHEMA_VERSION..OFF_SCHEMA_VERSION + 4]
                    .try_into()
                    .ok()?,
            ),
            region_size: u64::from_le_bytes(buf[OFF_SIZE..OFF_SIZE + 8].try_into().ok()?),
            handle: u64::from_le_bytes(buf[OFF_HANDLE..OFF_HANDLE + 8].try_into().ok()?),
            reply_port: u64::from_le_bytes(
                buf[OFF_REPLY_PORT..OFF_REPLY_PORT + 8].try_into().ok()?,
            ),
            name,
            name_len,
        })
    }
}

// ── Capability policy ───────────────────────────────────────────────────────

/// Which topics a subscriber may read.
///
/// A pattern is a `/`-separated path of ordinary name segments or the wildcard
/// segment `*` (which matches exactly one segment).  A pattern that is shorter
/// than the topic matches as a prefix, so a manifest can grant `robot` and mean
/// every topic below it, or grant `robot/*/state` and mean one segment deeper.
#[derive(Clone, Copy, Debug)]
pub struct ReadPolicy {
    allow_all: bool,
    count: u8,
    patterns: [Name; MAX_CAPS],
}

impl ReadPolicy {
    pub const fn allow_all() -> ReadPolicy {
        ReadPolicy {
            allow_all: true,
            count: 0,
            patterns: [Name::empty(); MAX_CAPS],
        }
    }

    pub const fn deny_all() -> ReadPolicy {
        ReadPolicy {
            allow_all: false,
            count: 0,
            patterns: [Name::empty(); MAX_CAPS],
        }
    }

    /// A policy that allows exactly the topics under `prefix`'s path.
    pub fn from_prefix(prefix: &str) -> ReadPolicy {
        let mut policy = ReadPolicy::deny_all();
        let _ = policy.add(prefix);
        policy
    }

    /// Add one pattern.  Returns false if the pattern is malformed or the set
    /// is full.
    pub fn add(&mut self, pattern: &str) -> bool {
        if self.count as usize >= MAX_CAPS {
            return false;
        }
        let Some(name) = Name::new(pattern) else {
            return false;
        };
        if !name.is_pattern() {
            return false;
        }
        self.patterns[self.count as usize] = name;
        self.count += 1;
        true
    }

    /// Whether reading `topic` is permitted.
    pub fn permits(&self, topic: &str) -> bool {
        if self.allow_all {
            return true;
        }
        let Some(topic) = Name::new(topic) else {
            return false;
        };
        let mut i = 0;
        while i < self.count as usize {
            if self.patterns[i].matches_prefix_of(&topic) {
                return true;
            }
            i += 1;
        }
        false
    }
}

// ── The table ───────────────────────────────────────────────────────────────

/// A fixed-capacity topic name.
#[derive(Clone, Copy, Debug)]
pub struct Name {
    bytes: [u8; MAX_NAME],
    len: u16,
}

impl Name {
    pub const fn empty() -> Name {
        Name {
            bytes: [0u8; MAX_NAME],
            len: 0,
        }
    }

    pub fn new(s: &str) -> Option<Name> {
        let b = s.as_bytes();
        if b.len() > MAX_NAME {
            return None;
        }
        let mut name = Name::empty();
        name.bytes[..b.len()].copy_from_slice(b);
        name.len = b.len() as u16;
        Some(name)
    }

    pub fn as_str(&self) -> &str {
        core::str::from_utf8(&self.bytes[..self.len as usize]).unwrap_or("")
    }

    /// A pattern is a topic name where some segments may be the wildcard `*`.
    fn is_pattern(&self) -> bool {
        let s = self.as_str();
        if s.is_empty() {
            return false;
        }
        let mut segment_empty = true;
        for byte in s.bytes() {
            match byte {
                b'/' => {
                    if segment_empty {
                        return false;
                    }
                    segment_empty = true;
                }
                b'*' => segment_empty = false,
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-' | b'.' => {
                    segment_empty = false
                }
                _ => return false,
            }
        }
        !segment_empty
    }

    /// True if this pattern matches `topic`, treating the pattern as a prefix
    /// (§6 "capabilities match by prefix").  A `*` segment matches any one
    /// non-empty topic segment.
    fn matches_prefix_of(&self, topic: &Name) -> bool {
        let pat = self.as_str().as_bytes();
        let top = topic.as_str().as_bytes();
        let (mut p, mut t) = (0usize, 0usize);
        loop {
            // Take one segment from each side.
            let pat_seg = segment(pat, &mut p);
            let top_seg = segment(top, &mut t);
            match pat_seg {
                None => return true, // pattern exhausted: prefix match
                Some(seg) => {
                    let Some(top_seg) = top_seg else {
                        return false; // pattern longer than topic
                    };
                    if seg != b"*" && seg != top_seg {
                        return false;
                    }
                }
            }
        }
    }
}

/// Slice off the next `/`-separated segment, advancing `pos` past the slash.
fn segment<'a>(bytes: &'a [u8], pos: &mut usize) -> Option<&'a [u8]> {
    if *pos >= bytes.len() {
        return None;
    }
    let start = *pos;
    while *pos < bytes.len() && bytes[*pos] != b'/' {
        *pos += 1;
    }
    let seg = &bytes[start..*pos];
    if *pos < bytes.len() {
        *pos += 1; // skip '/'
        if *pos >= bytes.len() {
            // trailing slash: yield the final empty segment so it fails to
            // match anything rather than silently matching.
            return Some(seg).filter(|s| !s.is_empty());
        }
    }
    if seg.is_empty() {
        None
    } else {
        Some(seg)
    }
}

/// What a successful lookup hands back.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Lookup {
    pub handle: u64,
    pub size: u64,
    pub kind: Kind,
    pub schema_id: u64,
    pub schema_version: u32,
}

/// Why a lookup failed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LookupError {
    NotFound,
    SchemaMismatch,
    Denied,
}

/// Why a registration failed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RegisterError {
    InvalidName,
    InvalidKind,
    InvalidSize,
    DuplicateHandle,
    TableFull,
    AdmissionFull,
    Unauthorized,
    StaleEpoch,
}

/// One registered topic.
#[derive(Clone, Copy, Debug)]
struct Entry {
    name: Name,
    schema_id: u64,
    schema_version: u32,
    kind: Kind,
    size: u64,
    handle: u64,
    sender_id: u64,
    writer_id: u64,
    writer_epoch: u64,
}

/// The registry table plus its read policy.
pub struct Registry {
    entries: [Option<Entry>; MAX_TOPICS],
    policy: ReadPolicy,
}

impl Default for Registry {
    fn default() -> Self {
        Self::new()
    }
}

impl Registry {
    /// An empty registry that allows every lookup.
    pub const fn new() -> Registry {
        Registry {
            entries: [None; MAX_TOPICS],
            policy: ReadPolicy::allow_all(),
        }
    }

    /// An empty registry gated by `policy`.
    pub const fn with_policy(policy: ReadPolicy) -> Registry {
        Registry {
            entries: [None; MAX_TOPICS],
            policy,
        }
    }

    pub fn policy(&self) -> &ReadPolicy {
        &self.policy
    }

    /// Owner metadata for a topic, if present.
    pub fn owner(&self, name: &str) -> Option<(u64, u64, u64)> {
        self.entries
            .iter()
            .flatten()
            .find(|entry| entry.name.as_str() == name)
            .map(|entry| (entry.sender_id, entry.writer_id, entry.writer_epoch))
    }

    /// True if any registered topic currently holds `handle`.
    pub fn contains_handle(&self, handle: u64) -> bool {
        self.entries
            .iter()
            .flatten()
            .any(|existing| existing.handle == handle)
    }

    /// True if a different registered topic already holds `handle`.
    pub fn contains_handle_for_other(&self, name: &str, handle: u64) -> bool {
        self.entries
            .iter()
            .flatten()
            .any(|existing| existing.handle == handle && existing.name.as_str() != name)
    }

    /// Register (or re-register) a topic.
    ///
    /// The caller has already granted it a read-only-capable handle and
    /// validated that the region is readable; this records the bookkeeping.
    /// Re-registering an existing name replaces the entry, which is what a
    /// publisher that restarted with `writer_epoch + 1` does (§7), and returns
    /// the replaced handle (when different from `handle`) so the caller can
    /// close it.  A handle that is already stored under another topic name is
    /// refused with [`RegisterError::DuplicateHandle`].
    pub fn register(
        &mut self,
        name: &str,
        schema_id: u64,
        schema_version: u32,
        kind: Kind,
        size: u64,
        handle: u64,
    ) -> Result<Option<u64>, RegisterError> {
        self.register_inner(
            name,
            schema_id,
            schema_version,
            kind,
            size,
            handle,
            None,
            false,
        )
    }

    /// Register a topic bound to a kernel-stamped sender and header writer.
    ///
    /// `allow_takeover` is used only when the previous owner is no longer live;
    /// epoch ordering is enforced for every replacement.
    pub fn register_owned(
        &mut self,
        name: &str,
        schema_id: u64,
        schema_version: u32,
        kind: Kind,
        size: u64,
        handle: u64,
        sender_id: u64,
        writer_id: u64,
        writer_epoch: u64,
        allow_takeover: bool,
    ) -> Result<Option<u64>, RegisterError> {
        self.register_inner(
            name,
            schema_id,
            schema_version,
            kind,
            size,
            handle,
            Some((sender_id, writer_id, writer_epoch)),
            allow_takeover,
        )
    }

    fn register_inner(
        &mut self,
        name: &str,
        schema_id: u64,
        schema_version: u32,
        kind: Kind,
        size: u64,
        handle: u64,
        owner: Option<(u64, u64, u64)>,
        allow_takeover: bool,
    ) -> Result<Option<u64>, RegisterError> {
        validate_registration(name, kind, size)?;
        let size = validate_size(size).expect("validate_registration checked the size");
        let Some(name) = Name::new(name) else {
            return Err(RegisterError::InvalidName);
        };
        if self.contains_handle_for_other(name.as_str(), handle) {
            return Err(RegisterError::DuplicateHandle);
        }
        let (sender_id, writer_id, writer_epoch) = owner.unwrap_or((0, 0, 0));
        if owner.is_some() && (sender_id == u64::MAX || writer_id == 0) {
            return Err(RegisterError::Unauthorized);
        }

        // Replace an existing entry in place.
        for slot in self.entries.iter_mut() {
            if let Some(existing) = slot {
                if existing.name.as_str() == name.as_str() {
                    if owner.is_some() {
                        if existing.sender_id != sender_id && !allow_takeover {
                            return Err(RegisterError::Unauthorized);
                        }
                        if writer_epoch <= existing.writer_epoch {
                            return Err(RegisterError::StaleEpoch);
                        }
                    }
                    let replaced = (existing.handle != handle).then_some(existing.handle);
                    *slot = Some(Entry {
                        name,
                        schema_id,
                        schema_version,
                        kind,
                        size,
                        handle,
                        sender_id,
                        writer_id,
                        writer_epoch,
                    });
                    return Ok(replaced);
                }
            }
        }
        // Else fill a free slot, subject to the per-sender admission cap.
        if owner.is_some() {
            let held = self
                .entries
                .iter()
                .flatten()
                .filter(|entry| entry.sender_id == sender_id)
                .count();
            if held >= MAX_TOPICS_PER_SENDER {
                return Err(RegisterError::AdmissionFull);
            }
        }
        for slot in self.entries.iter_mut() {
            if slot.is_none() {
                *slot = Some(Entry {
                    name,
                    schema_id,
                    schema_version,
                    kind,
                    size,
                    handle,
                    sender_id,
                    writer_id,
                    writer_epoch,
                });
                return Ok(None);
            }
        }
        Err(RegisterError::TableFull)
    }

    /// Remove a topic (publisher died / closed).  Returns the removed topic's
    /// handle so the caller can close it, or `None` if it did not exist.
    pub fn unregister(&mut self, name: &str) -> Option<u64> {
        for slot in self.entries.iter_mut() {
            if let Some(existing) = slot {
                if existing.name.as_str() == name {
                    let handle = existing.handle;
                    *slot = None;
                    return Some(handle);
                }
            }
        }
        None
    }

    /// Remove a topic only when the sender, handle and epoch all match.
    pub fn unregister_owned(
        &mut self,
        name: &str,
        sender_id: u64,
        expected_handle: u64,
        expected_epoch: u64,
    ) -> Result<u64, RegisterError> {
        for slot in self.entries.iter_mut() {
            if let Some(existing) = slot {
                if existing.name.as_str() == name {
                    if existing.sender_id != sender_id {
                        return Err(RegisterError::Unauthorized);
                    }
                    if existing.handle != expected_handle {
                        return Err(RegisterError::Unauthorized);
                    }
                    if existing.writer_epoch != expected_epoch {
                        return Err(RegisterError::StaleEpoch);
                    }
                    let handle = existing.handle;
                    *slot = None;
                    return Ok(handle);
                }
            }
        }
        Err(RegisterError::InvalidName)
    }

    /// Look a topic up for a subscriber whose schema expectation is `expected`.
    ///
    /// Checks the read policy first (a denied topic is indistinguishable from
    /// a missing one to a caller that may not have it, but the *service* sends
    /// a distinct `Denied` status so refusals are auditable — §6 requires
    /// audit receipts for refusals).
    pub fn lookup(&self, name: &str, expected: SchemaExpectation) -> Result<Lookup, LookupError> {
        if !self.policy.permits(name) {
            return Err(LookupError::Denied);
        }
        let entry = self
            .entries
            .iter()
            .flatten()
            .find(|e| e.name.as_str() == name)
            .ok_or(LookupError::NotFound)?;
        if entry.schema_id != expected.id || entry.schema_version != expected.major {
            return Err(LookupError::SchemaMismatch);
        }
        Ok(Lookup {
            handle: entry.handle,
            size: entry.size,
            kind: entry.kind,
            schema_id: entry.schema_id,
            schema_version: entry.schema_version,
        })
    }

    pub fn len(&self) -> usize {
        self.entries.iter().flatten().count()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// A registration size must be a whole number of pages, at least one header
/// page and within the kernel's cap — the same bounds a region's own header is
/// held to.
fn validate_size(size: u64) -> Option<u64> {
    if size < HEADER_PAGE as u64 || size % HEADER_PAGE as u64 != 0 {
        return None;
    }
    if size > MAX_REGION_BYTES as u64 {
        return None;
    }
    Some(size)
}

/// Check the parts of a registration that need no table and no memory access.
///
/// The service calls this *before* it maps a publisher's granted handle, so a
/// malformed name or an impossible size is refused without ever touching the
/// region.  [`Registry::register`] runs the same checks itself.
pub fn validate_registration(name: &str, kind: Kind, size: u64) -> Result<(), RegisterError> {
    if schema::validate_topic_name(name).is_err() || name.len() > MAX_NAME {
        return Err(RegisterError::InvalidName);
    }
    match kind {
        Kind::Latest | Kind::Ring => {}
        Kind::Pool => return Err(RegisterError::InvalidKind),
    }
    validate_size(size).ok_or(RegisterError::InvalidSize)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::schema_id;

    const MB: u64 = 1024 * 1024;

    fn expectation(name: &str, version: u32) -> SchemaExpectation {
        SchemaExpectation::named(name, version)
    }

    #[test]
    fn register_then_lookup_returns_the_handle_and_size() {
        let mut reg = Registry::new();
        let id = schema_id("robot/arm0/joint_state", 1);
        reg.register("robot/arm0/joint_state", id, 1, Kind::Latest, 8192, 0xABCD)
            .unwrap();
        let got = reg
            .lookup(
                "robot/arm0/joint_state",
                expectation("robot/arm0/joint_state", 1),
            )
            .unwrap();
        assert_eq!(got.handle, 0xABCD);
        assert_eq!(got.size, 8192);
        assert_eq!(got.kind, Kind::Latest);
        assert_eq!(got.schema_id, id);
        assert_eq!(reg.len(), 1);
    }

    #[test]
    fn an_unknown_topic_is_not_found() {
        let reg = Registry::new();
        assert_eq!(
            reg.lookup("robot/x", expectation("robot/x", 1)),
            Err(LookupError::NotFound)
        );
    }

    #[test]
    fn a_mismatched_schema_is_refused_not_guessed() {
        let mut reg = Registry::new();
        let id = schema_id("robot/arm0/state", 2);
        reg.register("robot/arm0/state", id, 2, Kind::Latest, 8192, 1)
            .unwrap();
        // Wrong major version.
        assert_eq!(
            reg.lookup("robot/arm0/state", SchemaExpectation::new(id, 1)),
            Err(LookupError::SchemaMismatch)
        );
        // Wrong id.
        assert_eq!(
            reg.lookup("robot/arm0/state", SchemaExpectation::new(id ^ 1, 2)),
            Err(LookupError::SchemaMismatch)
        );
    }

    #[test]
    fn a_topic_outside_the_read_capability_is_denied() {
        let mut reg = Registry::with_policy(ReadPolicy::from_prefix("robot"));
        reg.register("robot/arm0/state", 1, 1, Kind::Latest, 8192, 1)
            .unwrap();
        reg.register("sensor/lidar", 2, 1, Kind::Latest, 8192, 2)
            .unwrap();
        assert!(reg
            .lookup("robot/arm0/state", SchemaExpectation::new(1, 1))
            .is_ok());
        assert_eq!(
            reg.lookup("sensor/lidar", SchemaExpectation::new(2, 1)),
            Err(LookupError::Denied)
        );
    }

    #[test]
    fn capability_patterns_match_by_prefix_and_wildcard() {
        let mut policy = ReadPolicy::deny_all();
        assert!(!policy.permits("anything"));
        assert!(policy.add("robot"));
        assert!(policy.permits("robot"));
        assert!(policy.permits("robot/arm0/state")); // prefix
        assert!(!policy.permits("sensor/lidar"));
        assert!(!policy.permits("robotics/arm"));

        let mut segments = ReadPolicy::deny_all();
        assert!(segments.add("robot/*/state"));
        assert!(segments.permits("robot/arm0/state")); // * matches one segment
        assert!(segments.permits("robot/arm1/state/extra")); // prefix
        assert!(!segments.permits("robot/arm0/goal")); // wrong tail
        assert!(!segments.permits("robot/arm0/deep/state")); // * is exactly one
    }

    #[test]
    fn malformed_patterns_are_refused() {
        let mut policy = ReadPolicy::deny_all();
        assert!(!policy.add(""));
        assert!(!policy.add("/robot"));
        assert!(!policy.add("robot//state"));
        assert!(!policy.add("robot space"));
    }

    #[test]
    fn re_registration_replaces_in_place() {
        let mut reg = Registry::new();
        assert_eq!(reg.register("a/b", 1, 1, Kind::Latest, 8192, 10), Ok(None));
        assert_eq!(
            reg.register("a/b", 2, 1, Kind::Ring, 16384, 20),
            Ok(Some(10))
        );
        assert_eq!(reg.len(), 1);
        let got = reg.lookup("a/b", SchemaExpectation::new(2, 1)).unwrap();
        assert_eq!(got.handle, 20);
        assert_eq!(got.size, 16384);
        assert_eq!(got.kind, Kind::Ring);
    }

    #[test]
    fn owned_registration_enforces_sender_and_epoch_order() {
        let mut reg = Registry::new();
        let sender_a = (1u64 << 32) | 7;
        let sender_b = (2u64 << 32) | 9;
        assert_eq!(
            reg.register_owned("a/b", 1, 1, Kind::Latest, 8192, 10, sender_a, 7, 1, false),
            Ok(None)
        );
        assert_eq!(
            reg.register_owned("a/b", 1, 1, Kind::Latest, 8192, 11, sender_a, 7, 2, false),
            Ok(Some(10))
        );
        assert_eq!(
            reg.register_owned("a/b", 1, 1, Kind::Latest, 8192, 12, sender_a, 7, 2, false),
            Err(RegisterError::StaleEpoch)
        );
        assert_eq!(
            reg.register_owned("a/b", 1, 1, Kind::Latest, 8192, 13, sender_b, 9, 3, false),
            Err(RegisterError::Unauthorized)
        );
        assert_eq!(
            reg.register_owned("a/b", 1, 1, Kind::Latest, 8192, 14, sender_b, 9, 3, true),
            Ok(Some(11))
        );
        assert_eq!(reg.owner("a/b"), Some((sender_b, 9, 3)));
    }

    #[test]
    fn sender_admission_and_owned_unregister_are_bounded() {
        let mut reg = Registry::new();
        let sender = (1u64 << 32) | 3;
        let names = [
            "robot/topic0",
            "robot/topic1",
            "robot/topic2",
            "robot/topic3",
        ];
        for (i, name) in names.iter().enumerate() {
            assert_eq!(
                reg.register_owned(
                    name,
                    i as u64,
                    1,
                    Kind::Latest,
                    8192,
                    10 + i as u64,
                    sender,
                    3,
                    1,
                    false
                ),
                Ok(None)
            );
        }
        assert_eq!(
            reg.register_owned(
                "robot/fifth",
                99,
                1,
                Kind::Latest,
                8192,
                99,
                sender,
                3,
                1,
                false
            ),
            Err(RegisterError::AdmissionFull)
        );
        assert_eq!(
            reg.unregister_owned("robot/topic0", sender + 1, 10, 1),
            Err(RegisterError::Unauthorized)
        );
        assert_eq!(
            reg.unregister_owned("robot/topic0", sender, 11, 1),
            Err(RegisterError::Unauthorized)
        );
        assert_eq!(
            reg.unregister_owned("robot/topic0", sender, 10, 2),
            Err(RegisterError::StaleEpoch)
        );
        assert_eq!(reg.unregister_owned("robot/topic0", sender, 10, 1), Ok(10));
        assert_eq!(
            reg.register_owned(
                "robot/fifth",
                99,
                1,
                Kind::Latest,
                8192,
                99,
                sender,
                3,
                1,
                false
            ),
            Ok(None)
        );
    }

    #[test]
    fn duplicate_handle_under_another_topic_is_refused_until_replaced_or_unregistered() {
        let mut reg = Registry::new();
        assert_eq!(
            reg.register("robot/arm0/state", 1, 1, Kind::Latest, 8192, 10),
            Ok(None)
        );
        assert!(reg.contains_handle(10));
        // Another topic cannot hijack handle 10.
        assert_eq!(
            reg.register("robot/arm0/goal", 2, 1, Kind::Latest, 8192, 10),
            Err(RegisterError::DuplicateHandle)
        );
        assert_eq!(reg.len(), 1);

        // Re-registering the same topic with handle 20 returns the replaced handle 10.
        assert_eq!(
            reg.register("robot/arm0/state", 1, 1, Kind::Latest, 8192, 20),
            Ok(Some(10))
        );
        assert!(!reg.contains_handle(10));
        assert!(reg.contains_handle(20));

        // Now handle 10 is free to be used by a new registration.
        assert_eq!(
            reg.register("robot/arm0/goal", 2, 1, Kind::Latest, 8192, 10),
            Ok(None)
        );
        assert_eq!(reg.unregister("robot/arm0/state"), Some(20));
        assert_eq!(reg.unregister("robot/arm0/state"), None);
        assert!(!reg.contains_handle(20));
    }

    #[test]
    fn invalid_registrations_are_refused() {
        let mut reg = Registry::new();
        // Bad names.
        assert_eq!(
            reg.register("", 1, 1, Kind::Latest, 8192, 1),
            Err(RegisterError::InvalidName)
        );
        assert_eq!(
            reg.register("robot//x", 1, 1, Kind::Latest, 8192, 1),
            Err(RegisterError::InvalidName)
        );
        let long = "a".repeat(MAX_NAME + 1);
        assert_eq!(
            reg.register(&long, 1, 1, Kind::Latest, 8192, 1),
            Err(RegisterError::InvalidName)
        );
        // Bad sizes.
        assert_eq!(
            reg.register("a", 1, 1, Kind::Latest, 0, 1),
            Err(RegisterError::InvalidSize)
        );
        assert_eq!(
            reg.register("a", 1, 1, Kind::Latest, 8000, 1),
            Err(RegisterError::InvalidSize)
        );
        assert_eq!(
            reg.register("a", 1, 1, Kind::Latest, MAX_REGION_BYTES as u64 + 4096, 1),
            Err(RegisterError::InvalidSize)
        );
        // Pool is out of scope for v0.
        assert_eq!(
            reg.register("a", 1, 1, Kind::Pool, 8192, 1),
            Err(RegisterError::InvalidKind)
        );
    }

    #[test]
    fn the_table_is_bounded() {
        let mut reg = Registry::new();
        for i in 0..MAX_TOPICS {
            let name = std::format!("t/{i}");
            reg.register(&name, i as u64, 1, Kind::Latest, 8192, i as u64)
                .unwrap();
        }
        assert_eq!(reg.len(), MAX_TOPICS);
        assert_eq!(
            reg.register("one/too/many", 99, 1, Kind::Latest, 8192, 99),
            Err(RegisterError::TableFull)
        );
        assert_eq!(reg.unregister("t/0"), Some(0));
        assert_eq!(reg.unregister("t/0"), None);
    }

    #[test]
    fn the_largest_region_the_kernel_allows_is_accepted() {
        let mut reg = Registry::new();
        assert!(reg
            .register("big/frame", 1, 1, Kind::Latest, MAX_REGION_BYTES as u64, 1)
            .is_ok());
        assert_eq!(
            reg.register(
                "too/big",
                1,
                1,
                Kind::Latest,
                MAX_REGION_BYTES as u64 + 4096,
                1
            ),
            Err(RegisterError::InvalidSize)
        );
    }

    // ── Wire format ─────────────────────────────────────────────────────────

    #[test]
    fn a_register_message_round_trips() {
        let mut msg = Message::blank(MsgType::Register);
        assert!(msg.set_name("robot/arm0/state"));
        msg.schema_id = 0x1122_3344_5566_7788;
        msg.schema_version = 3;
        msg.kind = Kind::Latest as u32;
        msg.region_size = 8192;
        msg.handle = 0xDEAD_BEEF;
        msg.reply_port = 42;
        let mut buf = [0u8; 256];
        let n = msg.encode(&mut buf).unwrap();
        assert_eq!(n, HEADER_LEN + "robot/arm0/state".len());
        let back = Message::decode(&buf[..n]).unwrap();
        assert_eq!(back.msg_type, MsgType::Register);
        assert_eq!(back.name_str(), Some("robot/arm0/state"));
        assert_eq!(back.schema_id, msg.schema_id);
        assert_eq!(back.schema_version, msg.schema_version);
        assert_eq!(back.kind, Kind::Latest as u32);
        assert_eq!(back.region_size, 8192);
        assert_eq!(back.handle, 0xDEAD_BEEF);
        assert_eq!(back.reply_port, 42);
    }

    #[test]
    fn a_lookup_reply_round_trips() {
        let mut msg = Message::blank(MsgType::LookupReply);
        msg.status = Status::Ok;
        msg.set_name("a/b");
        msg.kind = Kind::Ring as u32;
        msg.region_size = 16384;
        msg.handle = 7;
        let mut buf = [0u8; 256];
        let n = msg.encode(&mut buf).unwrap();
        let back = Message::decode(&buf[..n]).unwrap();
        assert_eq!(back.msg_type, MsgType::LookupReply);
        assert_eq!(back.status, Status::Ok);
        assert_eq!(back.handle, 7);
        assert_eq!(back.region_size, 16384);
        assert_eq!(back.kind, Kind::Ring as u32);
        let mut header = [0u8; HEADER_LEN];
        header.copy_from_slice(&buf[..HEADER_LEN]);
        Message::write_encoded_handle(&mut header, 0x1234_5678);
        buf[..HEADER_LEN].copy_from_slice(&header);
        let patched = Message::decode(&buf[..n]).unwrap();
        assert_eq!(patched.handle, 0x1234_5678);
    }

    #[test]
    fn a_truncated_or_corrupt_message_is_refused() {
        assert!(Message::decode(&[0u8; HEADER_LEN - 1]).is_none());
        // Bad type.
        let mut buf = [0u8; HEADER_LEN];
        buf[OFF_TYPE] = 99;
        assert!(Message::decode(&buf).is_none());
        // Bad status.
        buf[OFF_TYPE] = MsgType::Register as u8;
        buf[OFF_STATUS] = 200;
        assert!(Message::decode(&buf).is_none());
        // Name length past the buffer.
        buf[OFF_STATUS] = Status::Ok.as_raw();
        buf[OFF_NAME_LEN..OFF_NAME_LEN + 2].copy_from_slice(&50u16.to_le_bytes());
        assert!(Message::decode(&buf).is_none());
        // Non-zero reserved.
        let mut msg = Message::blank(MsgType::Register);
        msg.set_name("a");
        let mut good = [0u8; 256];
        let n = msg.encode(&mut good).unwrap();
        good[OFF_RESERVED] = 1;
        assert!(Message::decode(&good[..n]).is_none());
    }

    #[test]
    fn the_longest_name_fits_under_the_ipc_message_cap() {
        let mut msg = Message::blank(MsgType::Register);
        let name = "a".repeat(MAX_NAME);
        assert!(msg.set_name(&name));
        let mut buf = [0u8; 512];
        let n = msg.encode(&mut buf).unwrap();
        assert_eq!(n, HEADER_LEN + MAX_NAME);
        assert!(n <= 256, "registration must fit one IPC message");
        // One byte past the policy cap is refused.
        let too_long = "a".repeat(MAX_NAME + 1);
        assert!(!msg.set_name(&too_long));
    }

    #[test]
    fn status_and_type_round_trip_through_their_raw_values() {
        for t in [
            MsgType::Register,
            MsgType::Lookup,
            MsgType::RegisterReply,
            MsgType::LookupReply,
            MsgType::Unregister,
        ] {
            assert_eq!(MsgType::from_raw(t as u8), Some(t));
        }
        for s in [
            Status::Ok,
            Status::NotFound,
            Status::SchemaMismatch,
            Status::BadRequest,
            Status::Denied,
            Status::GrantFailed,
        ] {
            assert_eq!(Status::from_raw(s.as_raw()), Some(s));
        }
        assert_eq!(MsgType::from_raw(0), None);
        assert_eq!(Status::from_raw(6), None);
    }

    #[test]
    fn a_message_survives_a_mutable_buffer_that_is_only_partly_used() {
        let mut msg = Message::blank(MsgType::Lookup);
        msg.set_name("robot/arm0/state");
        msg.schema_id = 5;
        msg.schema_version = 1;
        msg.reply_port = 9;
        let mut buf = [0xAAu8; 256];
        let n = msg.encode(&mut buf).unwrap();
        // Trailing bytes past the message are untouched and ignored.
        assert_eq!(buf[n], 0xAA);
        let back = Message::decode(&buf[..n]).unwrap();
        assert_eq!(back.name_str(), Some("robot/arm0/state"));
    }

    #[test]
    fn the_service_size_bound_matches_the_kernel_cap() {
        // Guard against the two constants drifting apart.
        assert_eq!(MAX_REGION_BYTES, 4 * 1024 * 1024);
        assert_eq!(MAX_REGION_BYTES as u64, 1024 * MB / 256);
    }

    #[test]
    fn validate_registration_is_the_same_gate_register_uses() {
        assert!(validate_registration("robot/a", Kind::Latest, 8192).is_ok());
        assert!(validate_registration("robot/a", Kind::Ring, 8192).is_ok());
        assert_eq!(
            validate_registration("", Kind::Latest, 8192),
            Err(RegisterError::InvalidName)
        );
        assert_eq!(
            validate_registration("robot/a", Kind::Pool, 8192),
            Err(RegisterError::InvalidKind)
        );
        assert_eq!(
            validate_registration("robot/a", Kind::Latest, 4095),
            Err(RegisterError::InvalidSize)
        );
        // Anything the validator accepts, register accepts too (with a free
        // slot): the two cannot disagree.
        let mut reg = Registry::new();
        assert!(validate_registration("robot/b", Kind::Latest, 12288).is_ok());
        assert!(reg
            .register("robot/b", 1, 1, Kind::Latest, 12288, 1)
            .is_ok());
    }
}
