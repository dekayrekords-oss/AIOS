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

#[path = "revision-f/source/user/shared/vision_policy.rs"]
pub mod vision_policy;
#[path = "revision-f/source/user/shared/vision_wire.rs"]
pub mod vision_wire;

use std::sync::atomic::{fence, AtomicU64, Ordering::{Relaxed, Release}};
use vision_policy::{Gate, INVALID, OPEN};
use vision_wire::{Camera, Prediction, Reading, ResultPage, PERIOD, PIXELS};

const ARM: u64 = 1_000_000_000;

#[repr(C, align(4096))]
struct Ram([AtomicU64; 2048]);

impl Ram {
    fn zeroed() -> Self {
        Self(core::array::from_fn(|_| AtomicU64::new(0)))
    }

    fn camera(&self) -> &Camera {
        // Aligned atomic RAM, initialized to zero with one camera writer.
        unsafe { Camera::mapped(self.0.as_ptr() as usize, core::mem::size_of::<Self>()).unwrap() }
    }

    fn result(&self) -> &ResultPage {
        // The camera and result are always in separate allocations.
        unsafe { ResultPage::mapped(self.0.as_ptr() as usize, 4096).unwrap() }
    }
}

fn expose(camera: &Camera, seq: u64) -> [u64; 12] {
    let ns = ARM + PERIOD * seq;
    let reading = Reading {
        id: camera.publish(seq, ns, &[0; PIXELS]).unwrap(),
        start: ns + 1,
        end: ns + 2,
        pred: Prediction { score: 100, ..Prediction::default() },
    };
    let mut words = [0; 12];
    words[..8].copy_from_slice(&reading.words());
    words[8] = seq;
    words
}

#[test]
fn interrupted_single_slot_is_rejected_without_moving() {
    // Force a reader between the writer's odd stamp and its commit at
    // every word boundary. This is the old Page<12> layout, including
    // the exact reader, vision policy and journal reason.
    let mut holds = 0;
    for cut in 0..=12 {
        let image = Ram::zeroed();
        let memory = Ram::zeroed();
        let camera = image.camera();
        let page: &slide_page::Page<12> = memory.result();
        let mut gate = Gate::new(ARM);
        for seq in 1..=3 {
            let words = expose(camera, seq);
            page.publish(&words);
            assert!(gate.check(page.read(), camera, words[4]));
        }
        assert_eq!(gate.cap, OPEN);
        let next = expose(camera, 4);
        assert_eq!(memory.0[0].load(Relaxed), 6);
        memory.0[0].store(7, Relaxed);
        fence(Release);
        for i in 0..cut {
            memory.0[i+1].store(next[i], Relaxed);
        }
        let during = page.read();
        assert!(during.is_none());
        assert!(gate.check(during, camera, next[4]+1));
        assert_eq!((gate.cap, gate.reason, gate.frames), (0, INVALID, 3));
        holds += 1;
        for i in cut..12 {
            memory.0[i+1].store(next[i], Relaxed);
        }
        memory.0[0].store(8, Release);
        assert_eq!(page.read(), Some(next));
    }
    assert_eq!(holds, 13);
    println!("WIRE_LEGACY interrupted={holds} invalid={holds} unsafe_releases=0");
}
