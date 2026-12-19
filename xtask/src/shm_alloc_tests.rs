//! Exercise the exact frame-charge state used under the process-table lock.
use crate::shm_model::{
    parse_prot, required_rights_bits, rights_allow_prot, QuotaError, ResourceQuotas,
    ResourceUsage, ShmFrameUsage, ShmProt, PROT_READ, PROT_RW, SHM_HUGE, SHM_PINNED,
};

#[test]
fn only_read_and_read_write_protection_words_parse() {
    for bits in 0..=0xff {
        let expected = match bits {
            PROT_READ => Some(ShmProt::ReadOnly),
            PROT_RW => Some(ShmProt::ReadWrite),
            _ => None,
        };
        assert_eq!(parse_prot(bits), expected, "prot={bits:#x}");
    }
    for bits in [0x100, 0x1_0000, u64::MAX] {
        assert_eq!(parse_prot(bits), None, "prot={bits:#x}");
    }
}

#[test]
fn every_rights_word_matches_the_capability_mask() {
    for held in u16::MIN..=u16::MAX {
        for (prot, need) in [(ShmProt::ReadOnly, 1), (ShmProt::ReadWrite, 3)] {
            assert_eq!(required_rights_bits(prot), need);
            assert_eq!(rights_allow_prot(held, prot), held & need == need);
        }
    }
}

#[test]
fn pinned_creates_accumulate_and_refusal_preserves_both_charges() {
    let q = ResourceQuotas::best_effort_default();
    let u = ResourceUsage::default();
    let mut frames = ShmFrameUsage::EMPTY;
    frames.reserve(q, u, 384, SHM_PINNED, 8192, 1024).unwrap();
    let before = frames;
    // A fresh usage snapshot must not reset the frame-lifetime charge.
    assert_eq!(
        frames.reserve(q, u, 129, SHM_PINNED, 8192, 1024),
        Err(QuotaError::PinnedQuotaExceeded)
    );
    assert_eq!(frames, before);
    frames.reserve(q, u, 128, SHM_PINNED, 8192, 1024).unwrap();
    assert_eq!(frames.pages, 512);
    assert_eq!(frames.pinned_pages, q.max_pinned_pages);
    let before = frames;
    assert_eq!(
        frames.reserve(q, u, 1, SHM_PINNED, 8192, 1024),
        Err(QuotaError::PinnedQuotaExceeded)
    );
    assert_eq!(frames, before);
    // Ordinary memory still consumes the ordinary ceiling, not the pin ceiling.
    frames.reserve(q, u, 1, 0, 8192, 1024).unwrap();
    assert_eq!(frames, ShmFrameUsage { pages: 513, pinned_pages: 512 });
    assert_eq!(QuotaError::PinnedQuotaExceeded.as_str(), "quota: max_pinned_pages exceeded");
}

#[test]
fn every_create_limit_and_counter_overflow_refuses_without_mutation() {
    let q = ResourceQuotas::best_effort_default();
    let u = ResourceUsage::default();
    let cases = [
        (ShmFrameUsage::EMPTY, ResourceUsage { handles: q.max_handles, ..u }, 8192,
            QuotaError::HandleQuotaExceeded),
        (ShmFrameUsage::EMPTY, ResourceUsage { shm_regions: q.max_shm_regions, ..u }, 8192,
            QuotaError::ShmRegionsQuotaExceeded),
        (ShmFrameUsage { pages: q.max_shm_pages, pinned_pages: 0 }, u, 8192,
            QuotaError::ShmPagesQuotaExceeded),
        (ShmFrameUsage::EMPTY, u, 1024, QuotaError::InsufficientPmmHeadroom),
        (ShmFrameUsage { pages: u64::MAX, pinned_pages: 0 }, u, 8192,
            QuotaError::ShmPagesQuotaExceeded),
        (ShmFrameUsage { pages: 0, pinned_pages: u64::MAX }, u, 8192,
            QuotaError::PinnedQuotaExceeded),
    ];
    for (mut frames, usage, free, why) in cases {
        let before = frames;
        assert_eq!(frames.reserve(q, usage, 1, SHM_PINNED, free, 1024), Err(why));
        assert_eq!(frames, before);
    }
}

#[test]
fn returned_frames_credit_their_own_kind_and_failed_create_can_retry() {
    let q = ResourceQuotas::best_effort_default();
    let u = ResourceUsage::default();
    let mut frames = ShmFrameUsage::EMPTY;
    frames.reserve(q, u, 512, SHM_PINNED | SHM_HUGE, 8192, 1024).unwrap();
    frames.reserve(q, u, 512, 0, 8192, 1024).unwrap();
    // Returning an ordinary region must not create pinned allowance.
    frames.release(512, false);
    assert_eq!(frames, ShmFrameUsage { pages: 512, pinned_pages: 512 });
    assert_eq!(frames.reserve(q, u, 1, SHM_PINNED, 8192, 1024),
        Err(QuotaError::PinnedQuotaExceeded));
    // The same operation credits a failed allocation that left no frames behind.
    frames.release(512, true);
    assert_eq!(frames, ShmFrameUsage::EMPTY);
    frames.reserve(q, u, 512, SHM_PINNED | SHM_HUGE, 8192, 1024).unwrap();
    assert_eq!(frames, ShmFrameUsage { pages: 512, pinned_pages: 512 });
}
