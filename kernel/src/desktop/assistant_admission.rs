//! Fallible assistant storage admission, shared by the panel and window queue.

use alloc::string::String;
use alloc::vec::Vec;

/// A successful reservation must leave capacity for len + additional without
/// changing the buffer's contents. Implementations may refuse with Err(()).
/// Supplying the operation lets host tests refuse each real admission stage.
pub trait Reserve {
    fn text(&mut self, into: &mut String, additional: usize) -> Result<(), ()>;
    fn slots<T>(&mut self, into: &mut Vec<T>, additional: usize) -> Result<(), ()>;
}

pub struct HeapReserve;

impl Reserve for HeapReserve {
    fn text(&mut self, into: &mut String, additional: usize) -> Result<(), ()> {
        into.try_reserve_exact(additional).map_err(|_| ())
    }

    fn slots<T>(&mut self, into: &mut Vec<T>, additional: usize) -> Result<(), ()> {
        into.try_reserve_exact(additional).map_err(|_| ())
    }
}

pub fn copy_text<R: Reserve>(text: &str, reserve: &mut R) -> Result<String, ()> {
    let mut owned = String::new();
    reserve.text(&mut owned, text.len())?;
    owned.push_str(text);
    Ok(owned)
}

/// A full queue already owns the slot the caller will free by dropping its
/// oldest entry after successful panel admission. Never evict during preparation.
pub fn queue_slot<T, R: Reserve>(
    pending: &mut Vec<T>, limit: usize, reserve: &mut R,
) -> Result<(), ()> {
    if limit == 0 {
        return Err(());
    }
    if pending.len() < limit {
        reserve.slots(pending, 1)?;
    }
    Ok(())
}

/// Programmatic submission keeps its full wire prompt, separately from the
/// panel's bounded display text. Both queue storage and copy precede publication.
pub fn queued_text<T, R: Reserve>(
    pending: &mut Vec<T>, limit: usize, text: &str, reserve: &mut R,
) -> Result<String, ()> {
    queue_slot(pending, limit, reserve)?;
    copy_text(text, reserve)
}
