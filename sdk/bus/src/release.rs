//! What a mapping does when it goes away.
//!
//! [`crate::sys::Mapping`] releases itself through this policy. `sys` only
//! builds for the AIOS user target (its constructors are syscalls), so the rule
//! lives here where the host tests can pin it: a mapping of a region this
//! process **created** closes its handle, and a mapping of a handle the kernel
//! **granted** never does.
//!
//! That second case is not a nicety. A caller that retries an attach — the
//! assistant's bridge helper attaching to `agent/llm/response` until a worker
//! has initialised that topic — would otherwise destroy its only way to try
//! again on the first failure, because dropping a mapping closes the handle it
//! was given. The kernel then logs a refusal on every later attempt.

/// Who owns the handle a mapping holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HandleKind {
    /// This process created the region, so the handle is its own to close.
    Owned,
    /// The handle was granted by the kernel. The mapping borrows it and must
    /// never close it.
    Borrowed,
}

/// What a mapping does when it is dropped, or when a constructor fails.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Release {
    /// Unmap, then close the handle.
    UnmapAndClose,
    /// Unmap only; the handle stays with whoever granted it.
    UnmapOnly,
}

impl HandleKind {
    /// The release a mapping of this kind performs.
    pub const fn release(self) -> Release {
        match self {
            HandleKind::Owned => Release::UnmapAndClose,
            HandleKind::Borrowed => Release::UnmapOnly,
        }
    }

    /// Whether the handle is closed on release.
    pub const fn closes_handle(self) -> bool {
        matches!(self.release(), Release::UnmapAndClose)
    }
}

#[cfg(test)]
mod tests {
    use super::{HandleKind, Release};

    #[test]
    fn an_owned_mapping_closes_its_handle_and_a_borrowed_one_does_not() {
        assert_eq!(HandleKind::Owned.release(), Release::UnmapAndClose);
        assert!(HandleKind::Owned.closes_handle());

        assert_eq!(HandleKind::Borrowed.release(), Release::UnmapOnly);
        assert!(
            !HandleKind::Borrowed.closes_handle(),
            "a borrowed mapping must never close a granted handle"
        );
    }

    #[test]
    fn the_two_kinds_cannot_be_confused() {
        assert_ne!(HandleKind::Owned, HandleKind::Borrowed);
        assert_ne!(HandleKind::Owned.release(), HandleKind::Borrowed.release());
    }
}
