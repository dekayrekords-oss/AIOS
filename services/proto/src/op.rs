use alloc::vec;
use alloc::vec::Vec;
use core::fmt;

use crate::ids::OpCode;

pub const MAX_OPS: u16 = 256;

/// Operational kind of a declared service operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpKind {
    /// Observable, side-effect-free (serial GET, block READ).
    Read,
    /// Mutating; requires an explicit capability grant and emits a receipt.
    Mutate,
}

/// One declared operation in a service's closed catalog.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OpEntry {
    pub name: &'static str,
    pub kind: OpKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpError {
    OutOfRange(u16),
    Duplicate(u16),
}

impl fmt::Display for OpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            OpError::OutOfRange(c) => write!(f, "opcode {c} out of range (max {MAX_OPS})"),
            OpError::Duplicate(c) => write!(f, "opcode {c} already declared"),
        }
    }
}

/// A service's closed operation catalog: children of `ops` are the only
/// requestable actions on the endpoint. Channels carry these types, never
/// free-form verbs.
#[derive(Clone, Debug)]
pub struct OpTable {
    entries: Vec<Option<OpEntry>>,
}

impl Default for OpTable {
    fn default() -> Self {
        Self::new()
    }
}

impl OpTable {
    pub fn new() -> Self {
        Self {
            entries: vec![None; MAX_OPS as usize],
        }
    }

    pub fn define(&mut self, code: u16, name: &'static str, kind: OpKind) -> Result<(), OpError> {
        if code >= MAX_OPS {
            return Err(OpError::OutOfRange(code));
        }
        if self.entries[code as usize].is_some() {
            return Err(OpError::Duplicate(code));
        }
        self.entries[code as usize] = Some(OpEntry { name, kind });
        Ok(())
    }

    pub fn get(&self, code: OpCode) -> Option<&OpEntry> {
        self.entries.get(code.0 as usize).and_then(Option::as_ref)
    }

    pub fn kind(&self, code: OpCode) -> Option<OpKind> {
        self.get(code).map(|e| e.kind)
    }

    pub fn is_mutating(&self, code: OpCode) -> bool {
        matches!(self.kind(code), Some(OpKind::Mutate))
    }

    pub fn ops(&self) -> impl Iterator<Item = (OpCode, &OpEntry)> + '_ {
        self.entries
            .iter()
            .enumerate()
            .filter_map(|(i, e)| e.as_ref().map(|e| (OpCode(i as u16), e)))
    }
}

#[cfg(test)]
mod tests {
    use super::OpKind::Mutate;
    use super::{OpError, OpTable, MAX_OPS};
    use crate::ids::op;

    #[test]
    fn define_and_query() {
        let mut t = OpTable::new();
        t.define(1, "get", Mutate).unwrap();
        assert_eq!(t.kind(op(1)), Some(Mutate));
        assert!(t.is_mutating(op(1)));
        assert_eq!(t.get(op(0)), None);
        assert_eq!(t.ops().count(), 1);
    }

    #[test]
    fn rejects_duplicate_and_out_of_range() {
        let mut t = OpTable::new();
        assert_eq!(t.define(3, "a", Mutate), Ok(()));
        assert_eq!(t.define(3, "b", Mutate), Err(OpError::Duplicate(3)));
        assert_eq!(
            t.define(MAX_OPS, "c", Mutate),
            Err(OpError::OutOfRange(MAX_OPS))
        );
    }
}
