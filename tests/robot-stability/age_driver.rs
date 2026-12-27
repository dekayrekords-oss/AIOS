//! Independent expiry checks for transitions on an emulated controller clock.
#[path = "revision-f/source/user/shared/slide_page.rs"]
pub mod slide_page;
#[path = "revision-f/source/user/shared/slide_cdr.rs"]
pub mod slide_cdr;
#[path = "revision-f/source/user/shared/vision_wire.rs"]
pub mod vision_wire;
#[path = "revision-f/source/user/shared/vision_policy.rs"]
pub mod vision_policy;

use std::collections::VecDeque;
use std::sync::atomic::AtomicU64;
use vision_policy::Gate;
use vision_wire::{Box2, Camera, Prediction, Reading, PIXELS};

const MS: u64 = 1_000_000;
const START: u64 = 100 * MS;
const STEP: u64 = 33_333_333;
const MAX_AGE: u64 = 90 * MS;

#[repr(C, align(4096))]
struct Storage([AtomicU64; 2048]);

fn data(c: &Camera, serial: u64, when: u64, delay: u64, ceiling: u64) -> [u64; 12] {
    let pred = match ceiling {
        160 => Prediction { score: 100, ..Prediction::default() },
        0 | 48 => Prediction {
            label: 1,
            score: 85,
            rect: Box2 { x: if ceiling == 0 { 40 } else { 7 }, y: 8, w: 20, h: 25 },
        },
        _ => unreachable!(),
    };
    let id = c.publish(serial, when, &[serial as u16; PIXELS]).unwrap();
    let mut packet = [0; 12];
    let observation = Reading { id, pred, start: when, end: when + delay };
    packet[..8].copy_from_slice(&observation.words());
    packet
}

#[derive(Default)]
struct Spec {
    entries: VecDeque<(u64, u64, u64)>,
    cap: u64,
}

impl Spec {
    // A valid input can restrict at once. Require a full recent window of
    // evidence for any increase. Continuing an existing lease is separate.
    fn receive(&mut self, serial: u64, time: u64, now: u64, suggested: u64) {
        if self.entries.back().is_some_and(|&(s, t, _)| s + 1 != serial || now - t >= MAX_AGE) {
            self.entries.clear();
            self.cap = 0;
        }
        self.entries.push_back((serial, time, suggested));
        while self.entries.len() > 3 {
            self.entries.pop_front();
        }
        self.cap = self.cap.min(suggested);
        if self.entries.len() == 3 &&
            self.entries.iter().all(|&(_, t, _)| t <= now && now - t < MAX_AGE) {
            self.cap = self.entries.iter().map(|e| e.2).min().unwrap();
        }
    }
}

fn align(ns: u64) -> u64 {
    ns.div_ceil(4 * MS) * 4 * MS
}

#[test]
fn exposure_time_at_the_instant_of_relaxation() {
    assert_eq!((STEP, MAX_AGE), (vision_wire::PERIOD, vision_wire::TTL));
    let (mut runs, mut inputs, mut polls, mut raised, mut withheld) = (0, 0, 0, 0, 0);
    let mut matched = [0; 3];
    let mut errors = [0; 3];
    let mut first = None;
    for initial in [None, Some(0), Some(48), Some(160)] {
        for a in [0, 48, 160] {
            for b in [0, 48, 160] {
                for c in [0, 48, 160] {
                    for skipped in [false, true] {
                        for lag in [1, 20*MS, MAX_AGE-2*STEP-1, MAX_AGE-2*STEP,
                                    MAX_AGE-2*STEP+1, 27*MS, 31*MS] {
                            for grid in [false, true] {
                                let backing = Storage([const { AtomicU64::new(0) }; 2048]);
                                // SAFETY: private aligned zeroed atomic storage. One writer
                                // and one emulated consumer, no outstanding reference on drop.
                                let cam = unsafe {
                                    Camera::mapped(backing.0.as_ptr() as usize, 16384).unwrap()
                                };
                                let mut real = Gate::new(START);
                                let mut expected = Spec::default();
                                let mut id = 0;
                                let mut script = Vec::new();
                                if let Some(p) = initial { script.extend([p; 3]); }
                                let focus = script.len() + 2;
                                script.extend([a, b, c, 160, 160, 160, 0]);
                                let mut first_stamp = 0;
                                let mut prior = None;
                                let mut previous_now = START;
                                for (n, proposal) in script.into_iter().enumerate() {
                                    id += 1 + u64::from(skipped && n == focus - 1);
                                    let t = START + id * STEP;
                                    if n == focus - 2 { first_stamp = t; }
                                    let lag_ns = if n == focus { lag } else { MS };
                                    let until = t + lag_ns;
                                    let now = if grid { align(until) } else { until };
                                    if grid {
                                        if let Some(packet) = prior {
                                            let mut tick = previous_now + 4 * MS;
                                            while tick < now {
                                                let before = real.cap;
                                                assert!(!real.check(Some(packet), cam, tick));
                                                assert_eq!(real.cap, before);
                                                polls += 1;
                                                tick += 4 * MS;
                                            }
                                        }
                                    }
                                    let packet = data(cam, id, t, lag_ns, proposal);
                                    let before = real.cap;
                                    let left = expected.cap;
                                    assert!(real.check(Some(packet), cam, now));
                                    expected.receive(id, t, now, proposal);
                                    assert!(real.cap <= proposal);
                                    if n == focus && !skipped {
                                        let age = now - first_stamp;
                                        let bin = match age.cmp(&MAX_AGE) {
                                            std::cmp::Ordering::Less => 0,
                                            std::cmp::Ordering::Equal => 1,
                                            std::cmp::Ordering::Greater => 2,
                                        };
                                        matched[bin] += 1;
                                        if real.cap > expected.cap {
                                            assert_eq!(before, left);
                                            errors[bin] += 1;
                                            first.get_or_insert((initial, a, b, c, age, real.cap, expected.cap));
                                        }
                                    }
                                    raised += usize::from(real.cap > expected.cap);
                                    withheld += usize::from(real.cap < expected.cap);
                                    previous_now = now;
                                    prior = Some(packet);
                                    inputs += 1;
                                }
                                assert_eq!(real.cap, 0);
                                assert_eq!(real.skipped, u64::from(skipped));
                                runs += 1;
                            }
                        }
                    }
                }
            }
        }
    }
    println!("\nCLOCK traces={runs} receipts={inputs} duplicate_polls={polls} excess={raised} withheld={withheld}");
    println!("AGE compared={matched:?} excess_at_transition={errors:?} first={first:?}");
    assert_eq!(runs, 3024);
    assert!(polls > 10_000 && matched.iter().all(|n| *n > 0));
    assert_eq!((raised, withheld), (0, 0), "a change in ceiling did not match the fresh-exposure contract");
}
