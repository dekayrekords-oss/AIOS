//! Single-writer AIOS virtual stage. Each cycle reads bounded snapshots,
//! evaluates the original vision and CBF policies, then publishes a real
//! ROS 2 JointState. No heap, blocking, I/O, parsing text or motor access.
use crate::{
    slide_cdr, slide_control::{Advice, Rail}, slide_page::MS,
    timing::{Release, PERIOD_NS}, vision_policy::Gate, vision_wire::{Camera,ResultPage},
};
// Extra sustained public host profile. Keep the original 10s contract
// for every ordinary run, using the same release and motion logic.
#[cfg(not(motion_endurance))]
pub const WINDOWS: usize = if cfg!(servo_soak) { 300_000 } else if cfg!(servo_minute) { 60_000 } else { 10_000 };
#[cfg(motion_endurance)]
pub const WINDOWS: usize = if cfg!(motion_two_hour) { 7_200_000 }
    else if cfg!(motion_hour) { 3_600_000 } else { 2_000_000 };
#[cfg(motion_two_hour)]
const _: () = assert!(cfg!(all(motion_hour, motion_relief)));
#[cfg(motion_hour)]
const _: () = assert!(cfg!(motion_endurance));
#[cfg(motion_endurance)]
const _: () = assert!(cfg!(all(servo_soak, servo_complete, motion_peer, target_os="linux")));
pub const DURATION: u64 = PERIOD_NS * WINDOWS as u64;
const _: () = assert!(PERIOD_NS == MS);
pub type Words = [u64; 12];

pub fn observation(words: Words) -> Option<(u64,u64,u64,i64)> {
    if words[0] == 0 { return None; }
    let wire: [u8; 80] = core::array::from_fn(|i| words[1+i/8].to_le_bytes()[i%8]);
    let (stamp,um,speed) = slide_cdr::decode(&wire)?;
    Some((words[0],stamp,um,speed))
}

pub fn pack(a: Advice) -> Words {
    let mut words = [0;12];
    words[..5].copy_from_slice(&[a.seq,a.tick,a.sensed,a.finished,a.offset as u64]);
    words
}

pub struct Controller {
    pub rail: Rail,
    pub gate: Gate,
}
impl Controller {
    pub fn new(arm: u64) -> Self {
        Self { rail: Rail::new(), gate: Gate::new(arm) }
    }
    pub fn issue(&mut self, edge: Release, now: u64, visual: Option<Words>,
                 advice: Option<Words>, camera: &Camera, topic: &ResultPage) -> Option<()> {
        if now < edge.wake_ns { return None; }
        self.gate.check(visual,camera,now);
        if let Some(m) = advice {
            self.rail.accept_servo(Advice{seq:m[0],tick:m[1],sensed:m[2],finished:m[3],
                                           offset:m[4] as i64}, now);
        }
        let ceiling = if now >= edge.next_ns { 0 } else { self.gate.cap as i64 };
        self.rail.step_servo(now,edge.skipped,ceiling);
        let bytes = slide_cdr::encode(now,self.rail.um as u64,self.rail.speed)?;
        let mut pkt = [0;12];
        pkt[0] = self.rail.tick;
        for (i,part) in bytes.chunks_exact(8).enumerate() {
            pkt[i+1] = u64::from_le_bytes(part.try_into().ok()?);
        }
        pkt[11] = self.rail.data[5];
        topic.publish(&pkt);
        Some(())
    }
}
