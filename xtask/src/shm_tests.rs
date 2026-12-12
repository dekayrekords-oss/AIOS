//! Host unit tests for Stage 1 user shared memory rules (`kernel/src/mm/shm_model.rs`).

#[path = "../../kernel/src/mm/shm_model.rs"]
mod shm_model;

use shm_model::{
    choose_auto_vaddr, parse_prot, required_rights_bits, rights_allow_prot, validate_create,
    validate_hint_vaddr, MAX_SHM_PAGES, PAGE_SIZE, SHM_FLAGS_MASK, SHM_HUGE, SHM_PINNED,
    USER_SHM_BASE, USER_SHM_LIMIT, USER_SHM_MIN_HINT,
};

const USER_TOP: u64 = 0x0000_7fff_ffff_ffff;

#[test]
fn create_rejects_bad_pages_and_nonzero_flags() {
    assert!(validate_create(0, 0).is_err());
    assert!(validate_create(MAX_SHM_PAGES + 1, 0).is_err());
    assert!(validate_create(1, 2).is_err()); // SHM_HUGE needs 512-page multiple
    assert!(validate_create(1, 4).is_err()); // unknown flag bit
    assert!(validate_create(1, SHM_FLAGS_MASK + 1).is_err());
    assert!(validate_create(4, u64::MAX).is_err());
    assert_eq!(validate_create(1, 0), Ok(1));
    assert_eq!(validate_create(MAX_SHM_PAGES, 0), Ok(MAX_SHM_PAGES));
    // M2-1 pinned/huge flags are valid, but huge regions must be huge-page
    // multiples even when pinned.
    assert_eq!(validate_create(1, SHM_PINNED), Ok(1));
    assert!(validate_create(1, SHM_HUGE).is_err());
    assert_eq!(validate_create(512, SHM_PINNED | SHM_HUGE), Ok(512));
}

#[test]
fn prot_parsing_and_rights_check() {
    assert_eq!(parse_prot(0), None);
    assert_eq!(parse_prot(2), None);
    assert_eq!(parse_prot(4), None);
    let ro = parse_prot(1).expect("1 is ReadOnly");
    let rw = parse_prot(3).expect("3 is ReadWrite");
    assert_eq!(required_rights_bits(ro), 1);
    assert_eq!(required_rights_bits(rw), 3);

    // READ-only handle can map RO, never RW.
    assert!(rights_allow_prot(1, ro));
    assert!(!rights_allow_prot(1, rw));
    // WRITE-only handle bits cannot map RO or RW cleanly without READ.
    assert!(!rights_allow_prot(2, ro));
    assert!(!rights_allow_prot(2, rw));
    // READ|WRITE handle can map both RO and RW.
    assert!(rights_allow_prot(3, ro));
    assert!(rights_allow_prot(3, rw));
    assert!(rights_allow_prot(0b1011, rw));
}

#[test]
fn hint_validation_enforces_alignment_bounds_and_overflow() {
    assert_eq!(validate_hint_vaddr(0, 1, USER_TOP), None);
    assert_eq!(validate_hint_vaddr(0x40_0000, 1, USER_TOP), None);
    assert_eq!(
        validate_hint_vaddr(USER_SHM_MIN_HINT - PAGE_SIZE, 1, USER_TOP),
        None
    );
    assert_eq!(
        validate_hint_vaddr(USER_SHM_MIN_HINT + 1, 1, USER_TOP),
        None
    );
    assert_eq!(
        validate_hint_vaddr(USER_TOP + 1 - PAGE_SIZE, 2, USER_TOP),
        None
    );
    assert_eq!(
        validate_hint_vaddr(USER_SHM_MIN_HINT, 4, USER_TOP),
        Some(USER_SHM_MIN_HINT + 4 * PAGE_SIZE)
    );
}

#[test]
fn auto_vaddr_skips_unsorted_occupied_spans_and_fills_gaps() {
    let p = PAGE_SIZE;
    assert_eq!(
        choose_auto_vaddr(&[], 2, USER_SHM_BASE, USER_SHM_LIMIT),
        Some(USER_SHM_BASE)
    );
    let occupied = [(USER_SHM_BASE + 3 * p, 2), (USER_SHM_BASE, 1)];
    // Gap at +1*p..+3*p holds 2 pages!
    assert_eq!(
        choose_auto_vaddr(&occupied, 2, USER_SHM_BASE, USER_SHM_LIMIT),
        Some(USER_SHM_BASE + p)
    );
    // Needs 3 pages -> skips gap and +3*p..+5*p -> lands at +5*p.
    assert_eq!(
        choose_auto_vaddr(&occupied, 3, USER_SHM_BASE, USER_SHM_LIMIT),
        Some(USER_SHM_BASE + 5 * p)
    );
    // Exhausted window returns None.
    assert_eq!(
        choose_auto_vaddr(
            &[(USER_SHM_BASE, 2)],
            2,
            USER_SHM_BASE,
            USER_SHM_BASE + 3 * p
        ),
        None
    );
}
