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
