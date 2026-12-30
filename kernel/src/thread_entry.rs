//! Checked handoff between a saved register frame and the thread lifecycle.
//! The dispatcher and pinned user memory are modeled. No operation is installed.
//! A trusted caller identifies the current thread, excludes concurrent changes
//! to its group and provides immutable aliases of the exact mapped pages.

use super::{policy, Access, Effect, Endpoint, Error, Group, Id, Page};
use super::{SET_TLS, THREAD_EXIT, THREAD_SELF, THREAD_SPAWN};
use crate::syscall::SyscallFrame;

const REQUEST: usize = 56;
const PAGE: usize = policy::PAGE_SIZE as usize;
const _: () = assert!(PAGE == 4096 && policy::CONTROL_BYTES == 32);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Fault { Invalid, Stale, Denied, Exhausted, Unavailable }

impl Fault {
    pub const fn legacy(self) -> u64 { u64::MAX }
}

impl From<Error> for Fault {
    fn from(e: Error) -> Self {
        match e {
            Error::Gone | Error::Sealed => Self::Stale,
            Error::Foreign | Error::NotWritable | Error::NotExecutable => Self::Denied,
            Error::Invalid | Error::Detached | Error::WouldCycle => Self::Invalid,
            Error::Resources | Error::Full | Error::Exhausted => Self::Exhausted,
            Error::Busy | Error::InFlight | Error::NoCpu | Error::Clock => Self::Unavailable,
        }
    }
}

type Checked<T> = Result<T, Fault>;

/// Kernel-side evidence only. No user register may name a page frame or owner.
#[derive(Clone, Copy)]
pub struct Borrowed<'a> {
    owner: Id,
    page: Page,
    data: &'a [u8; PAGE],
}

impl<'a> Borrowed<'a> {
    pub fn new(owner: Id, page: Page, data: &'a [u8; PAGE]) -> Self {
        Self { owner, page, data }
    }
}

fn packet<E: Endpoint>(g: &Group<E>, address: u64, pages: &[Borrowed<'_>]) -> Checked<[u64; 6]> {
    let end = address.checked_add(REQUEST as u64).ok_or(Fault::Invalid)?;
    if address < policy::USER_MIN || end > policy::USER_TOP || address & 7 != 0 {
        return Err(Fault::Invalid);
    }
    let mut buf = [0; REQUEST];
    let mut copied = 0usize;
    for p in pages {
        if copied == REQUEST { return Err(Fault::Invalid); }
        let here = address + copied as u64;
        if p.owner != g.owner() || g.mapping(here) != Some(p.page)
            || p.page.access == Access::Execute {
            return Err(Fault::Denied);
        }
        let offset = (here - p.page.base) as usize;
        let n = (REQUEST - copied).min(PAGE - offset);
        buf[copied..copied+n].copy_from_slice(&p.data[offset..offset+n]);
        copied += n;
    }
    if copied != REQUEST { return Err(Fault::Denied); }
    if buf[..8] != [1, 0, REQUEST as u8, 0, 0, 0, 0, 0] { return Err(Fault::Invalid); }
    let mut out = [0; 6];
    for (v, data) in out.iter_mut().zip(buf[8..].chunks_exact(8)) {
        *v = u64::from_le_bytes(data.try_into().map_err(|_| Fault::Invalid)?);
    }
    let control = out[4];
    if control != 0 {
        let last = control.checked_add(policy::CONTROL_BYTES as u64).ok_or(Fault::Invalid)?;
        if control < end && address < last { return Err(Fault::Invalid); }
    }
    Ok(out)
}

impl<E: Endpoint> Group<E> {
    /// The thread entry accepts no physical address, caller ID or TLS in r9.
    /// Issue the ordinary reservation only after the whole packet is valid.
    /// The existing commit path still owns mapping success, pinning and rollback.
    pub fn trap(&mut self, caller: Id, frame: &SyscallFrame,
                pages: &[Borrowed<'_>]) -> Checked<Effect> {
        self.caller(caller)?;
        let op = frame.rax;
        if frame.rdx != 0 || frame.r10 != 0 || frame.r8 != 0 { return Err(Fault::Invalid); }
        let args = match op {
            THREAD_SPAWN if frame.rsi == REQUEST as u64 => packet(self, frame.rdi, pages)?,
            THREAD_SELF | SET_TLS | THREAD_EXIT if frame.rsi == 0 && pages.is_empty()
                && (op != THREAD_SELF || frame.rdi == 0) => [frame.rdi, 0, 0, 0, 0, 0],
            _ => return Err(Fault::Invalid),
        };
        self.request(caller, op, args).map_err(Fault::from)
    }
}
