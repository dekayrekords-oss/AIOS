//! Discovery-side helpers shared with the (separate) registry service:
//! hierarchical topic names and the schema id the header carries
//! (`ROBOTICS_BUS_SPEC.md` §6).
//!
//! The registry itself is not part of this crate.  What lives here is the
//! part every publisher and subscriber needs: a stable, compile-time hash for
//! `(schema name, version)` and a validator for `robot/arm0/joint_state`
//! style names.

use crate::header::{Error, Region};

/// Longest topic name the wire format's users should carry.  The header does
/// not store the name (the registry does), so this is a policy bound.
pub const MAX_TOPIC_NAME: usize = 255;

/// FNV-1a, 64-bit.  Exposed because it is the primitive `schema_id` is built
/// from and because tests pin it to the published FNV vectors.
pub const fn fnv1a64(bytes: &[u8]) -> u64 {
    const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut hash = OFFSET;
    let mut i = 0;
    while i < bytes.len() {
        hash ^= bytes[i] as u64;
        hash = hash.wrapping_mul(PRIME);
        i += 1;
    }
    hash
}

/// `schema_id` for a topic: FNV-1a 64 over `name`, then a `0x00` separator,
/// then the four little-endian bytes of `version`.
///
/// The separator and the fixed-width version make the mapping unambiguous:
/// `("a1", 2)` and `("a", 12)` cannot collide by concatenation.  The spec
/// only says "64-bit hash of the schema name and version"; this is the
/// concrete construction this crate and its tests use, and a registry
/// implementation must use the same one to interoperate.
pub const fn schema_id(name: &str, version: u32) -> u64 {
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut hash = fnv1a64(name.as_bytes());
    hash ^= 0x00;
    hash = hash.wrapping_mul(PRIME);
    let version = version.to_le_bytes();
    let mut i = 0;
    while i < version.len() {
        hash ^= version[i] as u64;
        hash = hash.wrapping_mul(PRIME);
        i += 1;
    }
    hash
}

/// What a subscriber requires of a topic's schema.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SchemaExpectation {
    pub id: u64,
    /// The major version the subscriber was built against.  A different id
    /// or major version is refused, never guessed (§6).
    pub major: u32,
}

impl SchemaExpectation {
    pub const fn new(id: u64, major: u32) -> Self {
        SchemaExpectation { id, major }
    }

    /// The expectation for a `(name, version)` pair, hashed the same way a
    /// publisher would.
    pub const fn named(name: &str, version: u32) -> Self {
        SchemaExpectation {
            id: schema_id(name, version),
            major: version,
        }
    }
}

/// Refuse a topic whose schema id or major version differs from `expected`.
///
/// Only the user-target constructors call this, so the host library build
/// would otherwise report it as dead code.
#[cfg_attr(not(all(target_arch = "x86_64", target_os = "none")), allow(dead_code))]
pub(crate) fn check_schema(
    region: &Region,
    expected: Option<SchemaExpectation>,
) -> Result<(), Error> {
    if let Some(expected) = expected {
        let layout = region.layout();
        if layout.schema_id != expected.id || layout.schema_version != expected.major {
            return Err(Error::SchemaMismatch);
        }
    }
    Ok(())
}

/// A hierarchical topic name: non-empty, at most [`MAX_TOPIC_NAME`] bytes,
/// `/`-separated segments of `[A-Za-z0-9_.-]`, with no empty segment.
///
/// Examples: `robot/arm0/joint_state`, `llm/answers`.
pub fn validate_topic_name(name: &str) -> Result<(), Error> {
    if name.is_empty() || name.len() > MAX_TOPIC_NAME {
        return Err(Error::InvalidName);
    }
    let mut segment_empty = true;
    for byte in name.bytes() {
        match byte {
            b'/' => {
                if segment_empty {
                    return Err(Error::InvalidName);
                }
                segment_empty = true;
            }
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-' | b'.' => {
                segment_empty = false;
            }
            _ => return Err(Error::InvalidName),
        }
    }
    if segment_empty {
        return Err(Error::InvalidName);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fnv1a64_matches_the_published_vectors() {
        assert_eq!(fnv1a64(b""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(fnv1a64(b"a"), 0xaf63_dc4c_8601_ec8c);
        assert_eq!(fnv1a64(b"foobar"), 0x85944171f73967e8);
    }

    #[test]
    fn schema_id_is_deterministic_and_versioned() {
        let a = schema_id("robot/arm0/joint_state", 1);
        let b = schema_id("robot/arm0/joint_state", 1);
        let c = schema_id("robot/arm0/joint_state", 2);
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert_ne!(a, 0);
    }

    #[test]
    fn the_separator_makes_adjacent_names_unambiguous() {
        assert_ne!(schema_id("a1", 2), schema_id("a", 12));
        assert_ne!(schema_id("ab", 0), schema_id("a", 0));
    }

    #[test]
    fn schema_expectation_hashes_the_same_way() {
        let expectation = SchemaExpectation::named("robot/arm0/state", 3);
        assert_eq!(expectation.id, schema_id("robot/arm0/state", 3));
        assert_eq!(expectation.major, 3);
    }

    #[test]
    fn check_schema_refuses_a_mismatched_topic() {
        use crate::header::{Config, Region};
        use crate::test_support::Aligned;

        let mut buf = Aligned::<8192>::new();
        let id = schema_id("robot/arm0/state", 1);
        let region =
            unsafe { Region::init(buf.0.as_mut_ptr(), 8192, Config::latest(id, 1, 64)) }.unwrap();
        assert!(check_schema(&region, None).is_ok());
        assert!(check_schema(&region, Some(SchemaExpectation::new(id, 1))).is_ok());
        assert_eq!(
            check_schema(&region, Some(SchemaExpectation::new(id, 2))),
            Err(Error::SchemaMismatch)
        );
        assert_eq!(
            check_schema(&region, Some(SchemaExpectation::new(id ^ 1, 1))),
            Err(Error::SchemaMismatch)
        );
    }

    #[test]
    fn topic_names_are_hierarchical_segments() {
        for good in [
            "robot",
            "robot/arm0",
            "robot/arm0/joint_state",
            "llm/answers",
            "a-b_c.d/0",
        ] {
            assert!(validate_topic_name(good).is_ok(), "{good} should be valid");
        }
    }

    #[test]
    fn malformed_topic_names_are_refused() {
        for bad in [
            "",
            "/robot",
            "robot/",
            "robot//arm",
            "robot arm",
            "robot/arm0/",
            "robot/arm0#state",
        ] {
            assert_eq!(
                validate_topic_name(bad),
                Err(Error::InvalidName),
                "{bad} should be invalid"
            );
        }
        let long = "a".repeat(MAX_TOPIC_NAME + 1);
        assert_eq!(validate_topic_name(&long), Err(Error::InvalidName));
    }
}
