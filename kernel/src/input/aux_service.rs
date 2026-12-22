//! Bounded, single-consumer delivery of queued auxiliary bytes.
use aios_ps2kbd::{MouseDecoder, MousePacket};

/// Drain at most `budget` bytes. Return the number discarded for an unavailable mouse.
pub(super) fn drain(
    budget: u32,
    mouse_ready: bool,
    mouse: &mut MouseDecoder,
    mut pop: impl FnMut() -> Option<(u8, bool)>,
    mut deliver: impl FnMut(MousePacket),
) -> u32 {
    let mut discarded = 0;
    for _ in 0..budget {
        let Some((byte, resync)) = pop() else { break };
        if !mouse_ready {
            mouse.resync();
            discarded += 1;
            continue;
        }
        if resync {
            mouse.resync();
        }
        if let Some(packet) = mouse.push(byte) {
            deliver(packet);
        }
    }
    discarded
}
