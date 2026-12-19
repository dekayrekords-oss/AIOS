//! One held id per live window.
//!
//! Boot rollback already keeps an id when `destroy_window` returns false.
//! Runtime close uses the same rule: the owner may forget the id only after
//! a successful destroy. A refusal leaves the compositor painting that
//! window, so dropping the id would let the next open add a second one.

/// Whether the owner may forget the id it just asked `destroy_window` to remove.
///
/// `destroyed` is that call's bool. False means the window may still be in
/// the table, so the owner keeps the id and a later close can retry.
pub fn may_drop_id(destroyed: bool) -> bool {
    destroyed
}
