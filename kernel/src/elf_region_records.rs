//! Fallible allocation of the ELF loader's frame rollback ledger.

use alloc::vec::Vec;

pub(super) fn reserve(count: usize) -> Result<Vec<(u64, u64, u64)>, &'static str> {
    let mut records = Vec::new();
    records
        .try_reserve_exact(count)
        .map_err(|_| "cannot reserve program segment bookkeeping")?;
    Ok(records)
}

#[cfg(test)]
mod tests {
    use super::reserve;

    #[test]
    fn reservation_failure_returns_error() {
        // This count must overflow the vector's byte capacity on every target.
        assert_eq!(reserve(usize::MAX).unwrap_err(), "cannot reserve program segment bookkeeping");
    }

    #[test]
    fn reservation_covers_all_region_records() {
        let mut records = reserve(3).expect("reservation");
        let capacity = records.capacity();
        for i in 0..3 {
            records.push((i, i + 10, 1));
        }
        assert_eq!(records.len(), 3);
        assert_eq!(records.capacity(), capacity);
    }
}
