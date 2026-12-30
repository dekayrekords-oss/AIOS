pub const fn next_epoch(epoch: u16) -> u16 {
    let next = epoch.wrapping_add(1);
    if next == 0 {
        1
    } else {
        next
    }
}

pub const fn restart_allowed(restarts: u32, max_restarts: u32) -> bool {
    restarts < max_restarts
}

pub const fn writer_epoch_matches(writer_epoch: u16, current_epoch: u16) -> bool {
    writer_epoch == current_epoch
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServiceStatus {
    Alive,
    Dead,
    Pending,
    Retired,
}

/// A bounded control-plane client owns one window for its entire lifetime.
/// The response starts with the little-endian request number. The only
/// identity evidence is the receive header supplied by the kernel.
#[derive(Default)]
pub struct ReplyWindow {
    next: u64,
    pending: Option<(u64, u64)>,
}

impl ReplyWindow {
    pub fn begin(&mut self, current: Option<u64>) -> Option<u64> {
        let key = current?;
        if self.pending.is_some() || key as u16 == 0 || key >> 32 == 0 || key & 0xffff_0000 != 0 {
            return None;
        }
        self.next = self.next.checked_add(1)?;
        self.pending = Some((key, self.next));
        Some(self.next)
    }

    pub fn cancel(&mut self) {
        self.pending = None;
    }

    pub fn accept(&mut self, current: Option<u64>, sender_id: u64, body: &[u8]) -> bool {
        let Some((key, nonce)) = self.pending else { return false };
        if current != Some(key) || sender_id != key || !body.starts_with(&nonce.to_le_bytes()) {
            return false;
        }
        self.pending = None;
        true
    }
}
