//! Syscall-backed publishers and subscribers.
//!
//! This module is compiled only for the AIOS user target
//! (`x86_64-unknown-none`).  It owns the `SYS_SHM_*` mappings and reaches the
//! kernel through `userlib`'s named constants and wrappers — never raw
//! syscall numbers, which the integration lane renumbers.
//!
//! Each type takes ownership of the handles it maps and closes them on drop
//! (unmap first, then close).  A publisher's data handle stays available via
//! [`LatestPublisher::handle`] / [`RingPublisher::handle`] so the caller can
//! grant it read-only to a subscriber; a Kind 2 ring additionally exposes
//! [`RingPublisher::tail_handle`], which the subscriber must receive
//! read-write.  Kind 3 returns [`PoolHandles`] for its pool, descriptor and
//! tail regions.

use userlib::{handle_close, shm_create, shm_map, shm_unmap, SHM_PROT_READ, SHM_PROT_RW};

use crate::header::{
    declared_region_len, Config, Error, Kind, Layout, Region, TailRegion, FLAG_SINGLE_WRITER,
    HEADER_PAGE, MAX_REGION_BYTES, TAIL_REGION_BYTES,
};
use crate::latest;
use crate::pool;
use crate::release::HandleKind;
use crate::ring;
use crate::schema::{self, SchemaExpectation};

/// Current kernel shared-region cap (`shared_channel::MAX_SHM_PAGES`).
const MAX_PAGES: u64 = (MAX_REGION_BYTES / HEADER_PAGE) as u64;

/// Query the kernel-authoritative byte size of a Memory handle.
pub fn shm_info(handle: u64) -> Result<usize, Error> {
    let bytes = userlib::shm_info(handle).ok_or(Error::Syscall)?;
    usize::try_from(bytes).map_err(|_| Error::RegionTooLarge)
}

fn pages_for(bytes: usize) -> Result<u64, Error> {
    if bytes == 0 || bytes > MAX_REGION_BYTES {
        return Err(Error::RegionTooLarge);
    }
    let pages = bytes.div_ceil(HEADER_PAGE);
    if pages == 0 || pages as u64 > MAX_PAGES {
        return Err(Error::RegionTooLarge);
    }
    Ok(pages as u64)
}

/// One `SYS_SHM_CREATE` + `SYS_SHM_MAP` (or `SYS_SHM_MAP` of a granted
/// handle).
///
/// **Whether drop closes the handle depends on how the mapping was made**, and
/// the kind is the field below:
///
/// * [`create`](Mapping::create) and [`map`](Mapping::map) **own** the handle:
///   it is closed when the mapping goes away, so the caller must not keep using
///   it. On failure the caller still owns the handle and must close it (the
///   syscall-backed constructors do this by dropping the `Mapping` that
///   already owns it).
/// * [`map_borrowed`](Mapping::map_borrowed) **borrows** a granted handle: drop
///   unmaps and leaves the handle alone, so a caller that has to retry can try
///   again with the same handle.
///
/// A caller who assumes every mapping closes its handle will close a granted
/// one and lose the only way to retry — which is exactly the bug
/// [`RingSubscriber::open_sized_borrowed`] exists to avoid.
pub struct Mapping {
    handle: u64,
    /// Whether dropping this mapping closes the handle. See [`HandleKind`].
    kind: HandleKind,
    base: *mut u8,
    len: usize,
}

impl Mapping {
    /// Create a zero-filled region of `pages` pages and map it with `prot`
    /// ([`userlib::SHM_PROT_READ`] or [`userlib::SHM_PROT_RW`]).
    pub fn create(pages: u64, prot: u64) -> Result<Self, Error> {
        if pages == 0 || pages > MAX_PAGES {
            return Err(Error::RegionTooLarge);
        }
        let handle = shm_create(pages, 0).ok_or(Error::Syscall)?;
        match shm_map(handle, 0, prot) {
            Some(base) => Ok(Mapping {
                handle,
                kind: HandleKind::Owned,
                base: base as *mut u8,
                len: pages as usize * HEADER_PAGE,
            }),
            None => {
                let _ = handle_close(handle);
                Err(Error::Syscall)
            }
        }
    }

    /// Map a handle this process already holds (created or granted).
    ///
    /// The kernel maps the whole region and reports its authoritative byte
    /// length through `SYS_SHM_INFO`.
    ///
    /// Dropping this mapping **closes** the handle, exactly as it always has.
    /// A caller that has to retry a mapping should use
    /// [`map_borrowed`](Mapping::map_borrowed) instead, or the first failure
    /// takes the handle with it.
    pub fn map(handle: u64, prot: u64) -> Result<Self, Error> {
        Self::map_with(HandleKind::Owned, handle, prot)
    }

    /// [`map`](Mapping::map) for a handle this process does **not** own.
    ///
    /// Dropping this mapping, or a constructor failing after it, unmaps and
    /// leaves the handle alone, so the caller can try again with the same
    /// handle. That is what lets a subscriber attach to a topic that is not
    /// initialised yet without destroying its granted handles on the first
    /// attempt.
    pub fn map_borrowed(handle: u64, prot: u64) -> Result<Self, Error> {
        Self::map_with(HandleKind::Borrowed, handle, prot)
    }

    fn map_with(kind: HandleKind, handle: u64, prot: u64) -> Result<Self, Error> {
        let len = shm_info(handle)?;
        let base = shm_map(handle, 0, prot).ok_or(Error::Syscall)?;
        Ok(Mapping {
            handle,
            kind,
            base: base as *mut u8,
            len,
        })
    }

    /// Whether dropping this mapping closes its handle.
    pub fn closes_handle_on_drop(&self) -> bool {
        self.kind.closes_handle()
    }

    pub fn handle(&self) -> u64 {
        self.handle
    }

    pub fn base(&self) -> *mut u8 {
        self.base
    }

    /// Bytes the kernel reports for this mapping.
    pub fn mapped_len(&self) -> usize {
        self.len
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // Unmap first, then drop the handle; the kernel's close path also
        // unmaps, so a failed unmap is not a leak. A borrowed mapping unmaps
        // and leaves the handle with whoever granted it.
        let _ = shm_unmap(self.handle);
        if self.kind.closes_handle() {
            let _ = handle_close(self.handle);
        }
    }
}

/// Kind 1 publisher that owns its region.
pub struct LatestPublisher {
    core: latest::Publisher,
    map: Mapping,
}

impl LatestPublisher {
    /// Create and initialise a Kind 1 region.  `handle()` is the value to
    /// grant read-only to subscribers.
    pub fn create(config: Config) -> Result<Self, Error> {
        if config.kind != Kind::Latest {
            return Err(Error::KindMismatch);
        }
        let map = Mapping::create(pages_for(config.required_bytes()?)?, SHM_PROT_RW)?;
        let region = unsafe { Region::init(map.base(), map.mapped_len(), config)? };
        let core = unsafe { latest::Publisher::new(region)? };
        Ok(LatestPublisher { core, map })
    }

    /// Initialise a Kind 1 region in a handle this process already holds
    /// read-write (created by the caller or granted to it).
    ///
    /// `len` is the mapped region length the caller can prove, normally
    /// `pages * 4096`; the header is (re)written here, so the handle must not
    /// be shared with a subscriber yet.
    pub fn open(handle: u64, len: usize, config: Config) -> Result<Self, Error> {
        if config.kind != Kind::Latest {
            return Err(Error::KindMismatch);
        }
        let map = Mapping::map(handle, SHM_PROT_RW)?;
        let region = unsafe { Region::init(map.base(), len, config)? };
        let core = unsafe { latest::Publisher::new(region)? };
        Ok(LatestPublisher { core, map })
    }

    pub fn handle(&self) -> u64 {
        self.map.handle()
    }

    /// The mapped header region, for callers that drive the raw rotation.
    pub fn region(&self) -> &Region {
        self.core.region()
    }

    pub fn publish(&mut self, payload: &[u8], stamp_ns: u64, trace_id: u64) -> Result<u64, Error> {
        self.core.publish(payload, stamp_ns, trace_id)
    }

    pub fn layout(&self) -> Layout {
        self.core.layout()
    }

    pub fn close(&mut self) {
        self.core.close();
    }

    pub fn is_closed(&self) -> bool {
        self.core.is_closed()
    }
}

/// Kind 1 subscriber that owns its read-only mapping.
pub struct LatestSubscriber {
    core: latest::Subscriber,
    map: Mapping,
}

impl LatestSubscriber {
    /// Map a granted handle and attach to the region, deriving the region
    /// length from the header.  `expected` is the schema check §6 requires.
    ///
    /// # Safety
    ///
    /// The header-declared length is checked against the kernel-authoritative
    /// mapping size returned by `SYS_SHM_INFO`.
    pub unsafe fn open(handle: u64, expected: Option<SchemaExpectation>) -> Result<Self, Error> {
        let map = Mapping::map(handle, SHM_PROT_READ)?;
        let len = unsafe { declared_region_len(map.base())? };
        Self::from_mapping(map, len, expected)
    }

    /// Like [`open`](Self::open), but with a byte length the caller already
    /// knows (the header is still validated against it).
    ///
    /// # Safety
    ///
    /// `len` must be no greater than the bytes actually mapped for `handle`.
    pub unsafe fn open_sized(
        handle: u64,
        len: usize,
        expected: Option<SchemaExpectation>,
    ) -> Result<Self, Error> {
        let map = Mapping::map(handle, SHM_PROT_READ)?;
        Self::from_mapping(map, len, expected)
    }

    fn from_mapping(
        map: Mapping,
        len: usize,
        expected: Option<SchemaExpectation>,
    ) -> Result<Self, Error> {
        if len > map.mapped_len() {
            return Err(Error::RegionTooSmall);
        }
        let region = unsafe { Region::attach(map.base(), len, Kind::Latest)? };
        schema::check_schema(&region, expected)?;
        let core = unsafe { latest::Subscriber::new(region)? };
        Ok(LatestSubscriber { core, map })
    }

    pub fn latest(&self, now_ns: u64, out: &mut [u8]) -> Result<latest::Sample, Error> {
        self.core.latest(now_ns, out)
    }

    pub fn latest_seq(&self) -> u64 {
        self.core.latest_seq()
    }

    /// The mapped header region, for callers that drive the raw wait pattern.
    pub fn region(&self) -> &Region {
        self.core.region()
    }

    pub fn wait_until(&self, deadline_ms: u64) -> crate::header::WaitResult {
        self.core.wait_until(deadline_ms)
    }

    pub fn wait_timeout(&self, timeout_ms: u64) -> crate::header::WaitResult {
        self.core.wait_timeout(timeout_ms)
    }

    pub fn retry_count(&self) -> u64 {
        self.core.retry_count()
    }

    pub fn layout(&self) -> Layout {
        self.core.layout()
    }

    /// The read-only mapping this subscriber owns (kept alive for the
    /// region; exposed for diagnostics).
    pub fn mapping(&self) -> &Mapping {
        &self.map
    }
}

/// Kind 2 publisher: owns the payload region read-write and the tail region
/// read-write.
///
/// The tail page is shared with the subscriber, which writes `tail`/`notify`;
/// the publisher writes only `waiters` there.  It needs write access for that
/// one word, which is why both mappings are `SHM_PROT_RW`.
pub struct RingPublisher {
    core: ring::Publisher,
    data_map: Mapping,
    tail_map: Mapping,
}

impl RingPublisher {
    /// Create both regions.  Returns the publisher and the tail handle that
    /// must be granted read-write to the one subscriber; `handle()` is the
    /// payload handle to grant read-only.
    pub fn create(config: Config) -> Result<(Self, u64), Error> {
        if config.kind != Kind::Ring {
            return Err(Error::KindMismatch);
        }
        let data_map = Mapping::create(pages_for(config.required_bytes()?)?, SHM_PROT_RW)?;
        let data = unsafe { Region::init(data_map.base(), data_map.mapped_len(), config)? };
        // SYS_SHM_CREATE zero-fills, so the tail words are already 0.  The
        // publisher maps it RW because it owns the `waiters` word; the
        // subscriber owns `tail`/`notify`.
        let tail_map = Mapping::create(1, SHM_PROT_RW)?;
        let tail = unsafe { TailRegion::attach(tail_map.base(), tail_map.mapped_len())? };
        let core = unsafe { ring::Publisher::new(data, tail)? };
        let tail_handle = tail_map.handle();
        Ok((
            RingPublisher {
                core,
                data_map,
                tail_map,
            },
            tail_handle,
        ))
    }

    pub fn handle(&self) -> u64 {
        self.data_map.handle()
    }

    pub fn tail_handle(&self) -> u64 {
        self.tail_map.handle()
    }

    /// Current consumer tail counter, read from the mapped tail page.
    pub fn tail(&self) -> u64 {
        self.core.tail_region().tail()
    }

    /// Initialise a Kind 2 ring in handles this process already holds: the
    /// payload handle read-write, the tail page read-write (see [`Self::create`]
    /// for why the publisher maps the tail writable).
    pub fn open(
        data_handle: u64,
        data_len: usize,
        tail_handle: u64,
        config: Config,
    ) -> Result<Self, Error> {
        if config.kind != Kind::Ring {
            return Err(Error::KindMismatch);
        }
        // A subscriber already attached to this ring can observe `Corrupt`
        // until `open` returns — the data region is re-initialised before the
        // tail is reset — and must call `read` again; the helper does exactly
        // that.
        let data_map = Mapping::map(data_handle, SHM_PROT_RW)?;
        let data = unsafe { Region::init(data_map.base(), data_len, config)? };
        let tail_map = Mapping::map(tail_handle, SHM_PROT_RW)?;
        // The tail is INITIALISED, not attached: taking over a ring as its
        // publisher re-initialises the data region (the head goes back to 0), so
        // the consume counter has to go back to 0 with it. Attaching left the
        // old counter in place, and a second publisher over the same ring then
        // had `tail > head` — the subscriber's next read was `Corrupt` and the
        // new publisher's own publish failed. A restarted producer (a new LLM
        // worker opening `agent/llm/response`) hit exactly that, so a topic
        // answered once and was dead afterwards.
        let tail = unsafe { TailRegion::init(tail_map.base(), TAIL_REGION_BYTES)? };
        let core = unsafe { ring::Publisher::new(data, tail)? };
        Ok(RingPublisher {
            core,
            data_map,
            tail_map,
        })
    }

    pub fn publish(&mut self, payload: &[u8], stamp_ns: u64, trace_id: u64) -> Result<u64, Error> {
        self.core.publish(payload, stamp_ns, trace_id)
    }

    pub fn wait_for_space(&self, deadline_ms: u64) -> crate::header::WaitResult {
        self.core.wait_for_space(deadline_ms)
    }

    pub fn wait_for_space_timeout(&self, timeout_ms: u64) -> crate::header::WaitResult {
        self.core.wait_for_space_timeout(timeout_ms)
    }

    pub fn layout(&self) -> Layout {
        self.core.layout()
    }

    pub fn capacity(&self) -> u64 {
        self.core.capacity()
    }

    pub fn lossy(&self) -> bool {
        self.core.lossy()
    }

    pub fn close(&mut self) {
        self.core.close();
    }

    pub fn is_closed(&self) -> bool {
        self.core.is_closed()
    }
}

/// Kind 2 subscriber: owns the read-only payload mapping and the read-write
/// tail mapping.
pub struct RingSubscriber {
    core: ring::Subscriber,
    data_map: Mapping,
    tail_map: Mapping,
}

impl RingSubscriber {
    /// Map the two granted handles and attach.  `data_handle` must carry
    /// `READ`; `tail_handle` must carry `READ | WRITE`.
    ///
    /// # Safety
    ///
    /// The header-declared data length is checked against `SYS_SHM_INFO`, and
    /// this process must be the tail's exclusive consumer.
    pub unsafe fn open(
        data_handle: u64,
        tail_handle: u64,
        expected: Option<SchemaExpectation>,
    ) -> Result<Self, Error> {
        let data_map = Mapping::map(data_handle, SHM_PROT_READ)?;
        let len = unsafe { declared_region_len(data_map.base())? };
        Self::from_mappings(data_map, len, tail_handle, expected, HandleKind::Owned)
    }

    /// Like [`open`](Self::open), but with a payload byte length the caller
    /// already knows.
    ///
    /// # Safety
    ///
    /// `len` must fit the data mapping, and this process must be the tail's
    /// exclusive consumer.
    pub unsafe fn open_sized(
        data_handle: u64,
        len: usize,
        tail_handle: u64,
        expected: Option<SchemaExpectation>,
    ) -> Result<Self, Error> {
        let data_map = Mapping::map(data_handle, SHM_PROT_READ)?;
        Self::from_mappings(data_map, len, tail_handle, expected, HandleKind::Owned)
    }

    /// [`open_sized`](Self::open_sized) for granted handles the caller has to
    /// be able to try again: neither mapping closes its handle, so a failed
    /// attach (the topic is not initialised yet) leaves the handles intact and
    /// the next attempt can succeed.
    ///
    /// # Safety
    ///
    /// `len` must fit the data mapping, and this process must be the tail's
    /// exclusive consumer.
    pub unsafe fn open_sized_borrowed(
        data_handle: u64,
        len: usize,
        tail_handle: u64,
        expected: Option<SchemaExpectation>,
    ) -> Result<Self, Error> {
        let data_map = Mapping::map_borrowed(data_handle, SHM_PROT_READ)?;
        Self::from_mappings(data_map, len, tail_handle, expected, HandleKind::Borrowed)
    }

    fn from_mappings(
        data_map: Mapping,
        len: usize,
        tail_handle: u64,
        expected: Option<SchemaExpectation>,
        kind: HandleKind,
    ) -> Result<Self, Error> {
        if len > data_map.mapped_len() {
            return Err(Error::RegionTooSmall);
        }
        let data = unsafe { Region::attach(data_map.base(), len, Kind::Ring)? };
        schema::check_schema(&data, expected)?;
        let tail_map = match kind {
            HandleKind::Owned => Mapping::map(tail_handle, SHM_PROT_RW)?,
            HandleKind::Borrowed => Mapping::map_borrowed(tail_handle, SHM_PROT_RW)?,
        };
        if tail_map.mapped_len() < TAIL_REGION_BYTES {
            return Err(Error::RegionTooSmall);
        }
        let tail = unsafe { TailRegion::attach(tail_map.base(), tail_map.mapped_len())? };
        tail.reset_subscriber_waiters();
        let core = unsafe { ring::Subscriber::new(data, tail)? };
        Ok(RingSubscriber {
            core,
            data_map,
            tail_map,
        })
    }

    pub fn read(&self, out: &mut [u8]) -> Result<ring::Read, Error> {
        self.core.read(out)
    }

    pub fn wait_for_data(&self, deadline_ms: u64) -> crate::header::WaitResult {
        self.core.wait_for_data(deadline_ms)
    }

    pub fn wait_for_data_timeout(&self, timeout_ms: u64) -> crate::header::WaitResult {
        self.core.wait_for_data_timeout(timeout_ms)
    }

    pub fn layout(&self) -> Layout {
        self.core.layout()
    }

    pub fn capacity(&self) -> u64 {
        self.core.capacity()
    }

    pub fn lossy(&self) -> bool {
        self.core.lossy()
    }

    /// The payload mapping this subscriber owns (kept alive for the region).
    pub fn data_mapping(&self) -> &Mapping {
        &self.data_map
    }

    /// The read-write tail mapping this subscriber owns.
    pub fn tail_mapping(&self) -> &Mapping {
        &self.tail_map
    }
}

/// Handles for a Kind 3 topic.  Grant the pool and descriptor handles `READ`
/// only; grant the tail handle `READ | WRITE` to the single consumer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PoolHandles {
    pub pool: u64,
    pub descriptors: u64,
    pub tail: u64,
}

/// Kind 3 publisher: owns the frame pool, descriptor ring and tail mappings.
pub struct PoolPublisher {
    core: pool::Publisher,
    pool_map: Mapping,
    descriptor_map: Mapping,
    tail_map: Mapping,
}

impl PoolPublisher {
    /// Create a pool and a reliable descriptor ring.  `descriptor_slots` must
    /// be a power of two.  The returned handles are the values to grant to a
    /// subscriber; this publisher retains its own mappings and handle refs.
    pub fn create(config: Config, descriptor_slots: u32) -> Result<(Self, PoolHandles), Error> {
        if config.kind != Kind::Pool {
            return Err(Error::KindMismatch);
        }
        let descriptor_config = Config::ring(
            config.schema_id,
            config.schema_version,
            pool::DESCRIPTOR_SLOT_SIZE as u32,
            descriptor_slots,
        )
        .with_flags(config.flags & FLAG_SINGLE_WRITER);
        let pool_map = Mapping::create(pages_for(config.required_bytes()?)?, SHM_PROT_RW)?;
        let pool_region = unsafe { Region::init(pool_map.base(), pool_map.mapped_len(), config)? };
        let descriptor_map =
            Mapping::create(pages_for(descriptor_config.required_bytes()?)?, SHM_PROT_RW)?;
        let descriptor_region = unsafe {
            Region::init(
                descriptor_map.base(),
                descriptor_map.mapped_len(),
                descriptor_config,
            )
        }?;
        let tail_map = Mapping::create(1, SHM_PROT_RW)?;
        let tail = unsafe { TailRegion::attach(tail_map.base(), tail_map.mapped_len())? };
        // These freshly created mappings are exclusively owned by this value.
        let core = unsafe { pool::Publisher::new(pool_region, descriptor_region, tail) }?;
        let handles = PoolHandles {
            pool: pool_map.handle(),
            descriptors: descriptor_map.handle(),
            tail: tail_map.handle(),
        };
        Ok((
            PoolPublisher {
                core,
                pool_map,
                descriptor_map,
                tail_map,
            },
            handles,
        ))
    }

    pub fn handles(&self) -> PoolHandles {
        PoolHandles {
            pool: self.pool_map.handle(),
            descriptors: self.descriptor_map.handle(),
            tail: self.tail_map.handle(),
        }
    }

    pub fn acquire(&mut self) -> Result<pool::FrameWrite<'_>, Error> {
        self.core.acquire()
    }

    pub fn reclaim(&mut self) -> Result<(), Error> {
        self.core.reclaim()
    }

    pub fn layout(&self) -> Layout {
        self.core.layout()
    }

    pub fn tail(&self) -> u64 {
        self.core.tail()
    }

    pub fn frame_capacity(&self) -> usize {
        self.core.frame_capacity()
    }

    pub fn close(&mut self) {
        self.core.close()
    }

    pub fn is_closed(&self) -> bool {
        self.core.is_closed()
    }
}

/// Kind 3 subscriber: read-only pool/descriptor mappings and a read-write tail
/// mapping.  A checked-out frame stays in place until its lease is released.
pub struct PoolSubscriber {
    core: pool::Subscriber,
    _pool_map: Mapping,
    _descriptor_map: Mapping,
    _tail_map: Mapping,
}

impl PoolSubscriber {
    /// Map granted handles and attach, deriving lengths from the header.
    ///
    /// # Safety
    ///
    /// Declared geometries are checked against the kernel-authoritative mapping
    /// sizes from `SYS_SHM_INFO`. The caller must guarantee this process is the
    /// tail's exclusive consumer; the registry/grant layer must not give the
    /// tail to two subscribers.
    pub unsafe fn open(
        handles: PoolHandles,
        expected: Option<SchemaExpectation>,
    ) -> Result<Self, Error> {
        let pool_map = Mapping::map(handles.pool, SHM_PROT_READ)?;
        let pool_len = unsafe { declared_region_len(pool_map.base())? };
        let descriptor_map = Mapping::map(handles.descriptors, SHM_PROT_READ)?;
        let descriptor_len = unsafe { declared_region_len(descriptor_map.base())? };
        Self::from_mappings(
            pool_map,
            pool_len,
            descriptor_map,
            descriptor_len,
            handles.tail,
            expected,
        )
    }

    /// Like [`open`](Self::open), with mapped lengths the caller already knows.
    ///
    /// # Safety
    ///
    /// Both supplied lengths must be no greater than the bytes actually mapped
    /// for their handles, and this process must be the tail's exclusive consumer.
    pub unsafe fn open_sized(
        handles: PoolHandles,
        pool_len: usize,
        descriptor_len: usize,
        expected: Option<SchemaExpectation>,
    ) -> Result<Self, Error> {
        let pool_map = Mapping::map(handles.pool, SHM_PROT_READ)?;
        let descriptor_map = Mapping::map(handles.descriptors, SHM_PROT_READ)?;
        Self::from_mappings(
            pool_map,
            pool_len,
            descriptor_map,
            descriptor_len,
            handles.tail,
            expected,
        )
    }

    fn from_mappings(
        pool_map: Mapping,
        pool_len: usize,
        descriptor_map: Mapping,
        descriptor_len: usize,
        tail_handle: u64,
        expected: Option<SchemaExpectation>,
    ) -> Result<Self, Error> {
        if pool_len > pool_map.mapped_len() || descriptor_len > descriptor_map.mapped_len() {
            return Err(Error::RegionTooSmall);
        }
        let pool_region = unsafe { Region::attach(pool_map.base(), pool_len, Kind::Pool)? };
        schema::check_schema(&pool_region, expected)?;
        let descriptor_region =
            unsafe { Region::attach(descriptor_map.base(), descriptor_len, Kind::Ring) }?;
        if descriptor_region.layout().schema_id != pool_region.layout().schema_id
            || descriptor_region.layout().schema_version != pool_region.layout().schema_version
        {
            return Err(Error::SchemaMismatch);
        }
        let tail_map = Mapping::map(tail_handle, SHM_PROT_RW)?;
        if tail_map.mapped_len() < TAIL_REGION_BYTES {
            return Err(Error::RegionTooSmall);
        }
        let tail = unsafe { TailRegion::attach(tail_map.base(), tail_map.mapped_len())? };
        // The unsafe open contract guarantees one consumer-tail recipient; the
        // kernel's per-process mapping rule alone cannot enforce that across
        // processes.
        let core = unsafe { pool::Subscriber::new(pool_region, descriptor_region, tail) }?;
        Ok(PoolSubscriber {
            core,
            _pool_map: pool_map,
            _descriptor_map: descriptor_map,
            _tail_map: tail_map,
        })
    }

    pub fn checkout(&mut self) -> Result<Option<pool::FrameRead<'_>>, Error> {
        self.core.checkout()
    }

    pub fn checkout_at(&mut self, now_ns: u64) -> Result<Option<pool::CheckedFrame<'_>>, Error> {
        self.core.checkout_at(now_ns)
    }

    pub fn read(&mut self, out: &mut [u8]) -> Result<Option<pool::FrameInfo>, Error> {
        self.core.read(out)
    }

    pub fn wait_for_data(&self, deadline_ms: u64) -> crate::header::WaitResult {
        self.core.wait_for_data(deadline_ms)
    }

    pub fn wait_for_data_timeout(&self, timeout_ms: u64) -> crate::header::WaitResult {
        self.core.wait_for_data_timeout(timeout_ms)
    }

    pub fn layout(&self) -> Layout {
        self.core.layout()
    }

    pub fn tail(&self) -> u64 {
        self.core.tail()
    }
}

/// Monotonic bus time in nanoseconds, from `SYS_CLOCK_NS` (`userlib::clock_ns`).
///
/// Built on the kernel's calibrated `rdtsc`/`tsc_hz` with 128-bit scaling and a
/// global monotonic floor so cross-CPU readings never step backwards. Use this
/// to stamp published samples and as `now_ns` when checking staleness.
pub fn clock_ns() -> u64 {
    userlib::clock_ns()
}
