//! Compile the product wire, sample history and extracted readiness predicate.
#[path = "revision-f/source/kernel/src/desktop/onboard_wire.rs"]
pub mod onboard_wire;
#[path = "revision-f/source/kernel/src/desktop/robot_packet.rs"]
pub mod robot_packet;
#[path = "revision-f/source/user/shared/slide_cdr.rs"]
pub mod slide_cdr;
#[path = "revision-f/source/user/shared/slide_page.rs"]
pub mod slide_page;

use slide_page::MS;
include!(env!("AFFINITY_SOURCE"));

#[test]
fn first_dispatch_is_charged_to_its_own_worker() {
    let group = 27 * MS;
    let cutoff = group + 3_000 * MS;
    let mut avoided = 0;
    for lane in 0..3 {
        let want = 2_u32 << lane;
        for load_ms in [0, 25, 250, 999, 1000, 1001, 1490, 2200, 2999] {
            let born = group + load_ms * MS;
            for wait_ns in [0, 1, 5 * MS, 999 * MS, 1000 * MS, 1000 * MS + 1, 2200 * MS] {
                let now = born + wait_ns;
                // Earlier logic took one second from the start of all loads.
                let old_fault = now > cutoff.saturating_sub(2_000 * MS);
                let revised = affinity_fault(0, want, false, born, now);
                assert_eq!(revised, wait_ns > 1_000 * MS);
                if old_fault && !revised && now < cutoff {
                    avoided += 1;
                }
                for mask in 0..16 {
                    for armed in [false, true] {
                        let reject = affinity_fault(mask, want, armed, born, now);
                        let should_wait = !armed && mask == 0 && wait_ns <= 1000 * MS;
                        assert_eq!(reject, mask != want && !should_wait);
                    }
                }
            }
        }
        assert!(affinity_fault(0, want, false, 0, 0));
        assert!(affinity_fault(0, want, false, group, group - 1));
        assert!(!affinity_fault(0, want, false, u64::MAX-1, u64::MAX));
        assert!(affinity_fault(u32::MAX, want, false, group, group));
    }
    assert!(avoided > 0);
    println!("WIRE_AFFINITY checks=6048 early_revocations_prevented={avoided}");
}
